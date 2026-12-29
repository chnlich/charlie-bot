//! Reads of a session's events by type, for a reader that uses a few types of a long log.
//!
//! A line whose first bytes prove another type is skipped unparsed, and nothing read here enters the event cache, so
//! the log's other events cost no parse and no memory. An event list that is already cached is filtered instead.
//! A read of archived and live events takes them from the fact checkpoint when it can ([`crate::checkpoint_typed`]).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use charliebot_core::fsutil::FileBytes;
use charliebot_core::io_ledger;
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::off_worker::off_worker;
use memchr::memchr_iter;

use crate::events::ChatEventHistory;
use crate::file_scan::{open_fact_file, type_head_verdict};
use crate::lock::lock;
use crate::ndjson;
use crate::{ChatEvent, CompactValue, SharedChatEvent, Store, StoreResult};

/// The wall time from which a by-type history read is logged.
const SLOW_TYPED_READ: Duration = Duration::from_millis(500);

/// The bytes of a line's head that [`type_head_verdict`] reads.
const HEAD_BYTES: usize = 256;

/// The `read_accounting` category of a by-type history read, from the checkpoint or from the logs.
pub(crate) const TYPED_READ_CATEGORY: &str = "typed_history";

impl Store {
  /// The live log's events whose type is in `types`, in log order: [`Store::load_chat_events_shared_sync`] filtered.
  pub fn load_typed_events_sync(
    &self,
    session_id: &str,
    types: &[&str],
  ) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    io_ledger::measured(TYPED_READ_CATEGORY, || {
      let live = self.capture_typed(session_id)?;
      Ok(Arc::new(typed_live_events(&live, types)))
    })
  }

  /// The archived and live events whose type is in `types`, in log order: [`Store::load_all_facts_view_sync`]
  /// filtered. Like it, the archived part ends at the archive offset.
  pub fn load_typed_facts_view_sync(
    &self,
    session_id: &str,
    types: &[&str],
  ) -> StoreResult<ChatEventHistory> {
    io_ledger::measured(TYPED_READ_CATEGORY, || self.typed_facts_view(session_id, types))
  }

  fn typed_facts_view(&self, session_id: &str, types: &[&str]) -> StoreResult<ChatEventHistory> {
    let started = Instant::now();
    let captured = self.capture_typed(session_id)?;
    let offset = captured.archive_offset;
    if let Some(history) =
      off_worker(|| self.typed_history_from_checkpoint(session_id, &captured, types))?
    {
      self.log_slow_typed_read(session_id, types, started, true)?;
      return Ok(history);
    }
    let live = Arc::new(typed_live_events(&captured, types));
    let mut remaining = offset;
    let mut archived = Vec::new();
    if remaining > 0 {
      off_worker(|| -> StoreResult<()> {
        for path in self.archive_paths(session_id)?.iter() {
          // An unreadable archive contributes nothing, as in the full read.
          match scan_typed(path, types, remaining.saturating_add(1), &mut archived) {
            // The offset counts parsed events. If extra lines exist, a malformed line can
            // shift the boundary, so use the original parser to locate it.
            Ok(lines) if lines > remaining => {
              archived = self.load_archive_range(session_id, 0, offset)?;
              archived.retain(|event| has_type(event, types));
              break;
            }
            Ok(lines) => remaining -= lines,
            Err(error) => {
              tracing::debug!(session_id, path = %path.display(), error = %error, "archive_read_failed");
            }
          }
        }
        Ok(())
      })?;
    }
    self.log_slow_typed_read(session_id, types, started, false)?;
    Ok(ChatEventHistory { archived, live })
  }

  /// Logs a by-type read of a session's archived and live logs that took [`SLOW_TYPED_READ`] or more, with the bytes of
  /// both, so a slow request that reads by type names the session and its history. The sizes are the files', not the
  /// bytes read: with `checkpoint` set, the fact checkpoint answered and the covered logs were not read.
  pub(crate) fn log_slow_typed_read(
    &self,
    session_id: &str,
    types: &[&str],
    started: Instant,
    checkpoint: bool,
  ) -> StoreResult<()> {
    let elapsed = started.elapsed();
    if elapsed < SLOW_TYPED_READ {
      return Ok(());
    }
    let bytes = |path: &Path| std::fs::metadata(path).map_or(0, |metadata| metadata.len());
    let archives = self.archive_paths(session_id)?;
    tracing::info!(
      target: STORE_LOG_TARGET,
      session = %session_id,
      types = ?types,
      checkpoint,
      live_bytes = bytes(&self.chat_events_path(session_id)),
      archives = archives.len(),
      archive_bytes = archives.iter().map(|path| bytes(path)).sum::<u64>(),
      elapsed_ms = elapsed.as_millis() as u64,
      "typed_history_read_slow"
    );
    Ok(())
  }

  /// What a by-type read takes under one hold of the session's event-cache lock, which a recycle holds while it moves
  /// lines. The scan runs after the lock is released, so no append waits for it.
  pub(crate) fn capture_typed(&self, session_id: &str) -> StoreResult<TypedCapture> {
    let cache_entry = self.events_cache_entry(session_id);
    let cache = lock(&cache_entry, "session event cache mutex");
    let cached = cache.as_ref().map(|cached| Arc::clone(&cached.events));
    let log = open_fact_file(&self.chat_events_path(session_id))?;
    Ok(TypedCapture { cached, log, archive_offset: self.read_archive_offset(session_id)? })
  }
}

/// The live history of one by-type read: the cached events, the log's bytes as they stood, and the archive offset.
pub(crate) struct TypedCapture {
  pub(crate) cached: Option<Arc<Vec<SharedChatEvent>>>,
  pub(crate) log: Option<FileBytes>,
  pub(crate) archive_offset: usize,
}

fn typed_live_events(captured: &TypedCapture, types: &[&str]) -> Vec<SharedChatEvent> {
  if let Some(cached) = &captured.cached {
    return cached.iter().filter(|event| has_type(event, types)).map(Arc::clone).collect();
  }
  let mut events = Vec::new();
  if let Some(log) = &captured.log {
    off_worker(|| scan_typed_lines(log, types, usize::MAX, &mut events));
  }
  events
}

pub(crate) fn has_type(event: &ChatEvent, types: &[&str]) -> bool {
  event.get("type").and_then(CompactValue::as_str).is_some_and(|kind| types.contains(&kind))
}

/// Push the events of `types` among the first `limit` non-blank lines of `path` to `events`, and return how many such
/// lines it visited. A missing file holds none.
fn scan_typed(
  path: &Path,
  types: &[&str],
  limit: usize,
  events: &mut Vec<SharedChatEvent>,
) -> StoreResult<usize> {
  let Some(map) = open_fact_file(path)? else { return Ok(0) };
  Ok(scan_typed_lines(&map, types, limit, events).0)
}

/// [`scan_typed`] over `bytes`: the lines it visited, and the offset where the first line it did not visit begins.
pub(crate) fn scan_typed_lines(
  bytes: &[u8],
  types: &[&str],
  limit: usize,
  events: &mut Vec<SharedChatEvent>,
) -> (usize, usize) {
  let ends = memchr_iter(b'\n', bytes).chain([bytes.len()]);
  let mut start = 0;
  let mut lines = 0;
  for end in ends {
    if lines == limit {
      break;
    }
    let line = &bytes[start.min(end)..end];
    start = end + 1;
    if line.iter().all(u8::is_ascii_whitespace) {
      continue;
    }
    lines += 1;
    if type_head_verdict(&line[..line.len().min(HEAD_BYTES)], types) == Some(false) {
      continue;
    }
    if let Some(event) = ndjson::parse_line_compact(line)
      && has_type(&event, types)
    {
      events.push(Arc::new(event));
    }
  }
  (lines, start.min(bytes.len()))
}

#[cfg(test)]
#[path = "typed_reads_tests.rs"]
mod tests;
