use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use charliebot_core::fsutil;
use charliebot_core::logging::STORE_LOG_TARGET;
use memchr::{memchr_iter, memchr2, memchr2_iter};
use serde_json::Value;

#[cfg(test)]
use crate::chat_events::append_event;
use crate::chat_events::is_chat_events_archive;
use crate::compact::CompactValue;
use crate::event_state::{
  LINE_INDEX_STRIDE, LIVE_RANGE_WALK_BYTE_BUDGET, LineIndex, LiveRangeMemo, ParsedLiveLine, SharedLiveLines,
  TAIL_WINDOW_SIZE, TYPE_HEAD_PROOF_BYTES, TailLineWalk,
};
pub(crate) use crate::event_types::FileIdentity;
pub use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::layout;
use crate::lock::lock;
#[cfg(test)]
use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::ndjson;
use crate::read_memos::{FileSignature, clock_ns, file_signature};
use crate::run_logs;
use crate::store::{CachedChatEvents, HistoryWork};
use crate::{ControlGuard, Store, StoreError, StoreResult};

/// The whole-log chat-events load size over which a load logs its file, size and wall time. Loads under it never
/// log, so the log grows only on the boot's large reads.
pub(crate) const WHOLE_LOG_LOGGED_BYTES: u64 = 1_000_000;

/// Archived event values plus the live history's shared cache, traversed without cloning live events.
pub struct ChatEventHistory {
  archived: Vec<SharedChatEvent>,
  live: Arc<Vec<SharedChatEvent>>,
}

impl ChatEventHistory {
  /// Visit archived facts first and the live log second, as `fact_history` does.
  pub fn iter(&self) -> impl DoubleEndedIterator<Item = &ChatEvent> {
    self.archived.iter().map(Arc::as_ref).chain(self.live.iter().map(Arc::as_ref))
  }

  /// Number of archived and live events in this view.
  pub fn len(&self) -> usize {
    self.archived.len() + self.live.len()
  }

  /// Whether the archive and live history are both empty.
  pub fn is_empty(&self) -> bool {
    self.archived.is_empty() && self.live.is_empty()
  }
}

/// A node's live history as the event cache holds it: the cached list and its generation, or, while the cache is cold,
/// the identity of the log file.
pub(crate) enum LiveHistory {
  Cached { generation: u64, identity: Arc<()>, events: Arc<Vec<SharedChatEvent>> },
  Cold(Option<FileIdentity>),
}

pub(crate) type LiveEventSnapshot = (u64, Arc<()>, Arc<Vec<SharedChatEvent>>);

impl LiveHistory {
  /// The history that a caller holding the session's event cache lock sees: the cached list, or the log identity while
  /// the cache is cold.
  pub(crate) fn under_cache_lock(cache: &Option<CachedChatEvents>, identity: Option<FileIdentity>) -> Self {
    match cache {
      Some(cached) => LiveHistory::Cached {
        generation: cached.generation,
        identity: Arc::clone(&cached.identity),
        events: Arc::clone(&cached.events),
      },
      None => LiveHistory::Cold(identity),
    }
  }
}

/// A stable cache identity plus either the full event list or its newly appended suffix.
pub struct ChatEventsDelta {
  pub generation: u64,
  pub start_index: usize,
  pub event_count: usize,
  pub events: Arc<Vec<SharedChatEvent>>,
}

/// A selected event range that borrows the cached list when no archive is present.
pub struct SharedChatEventRange {
  pub events: Arc<Vec<SharedChatEvent>>,
  pub range: std::ops::Range<usize>,
}

impl Store {
  /// Append one control fact while the caller holds the tree-wide control lock, then notify the sidebar of its type.
  pub async fn append_control_fact(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    event: Value,
  ) -> StoreResult<ChatEvent> {
    self.require_control_guard(guard)?;
    let event = self.append_chat_event(session_id, event).await?;
    self.notify_task_tree_changed(session_id).await;
    Ok(event)
  }

  /// Read the live event log, using the in-memory parsed-event cache after the first read.
  pub fn load_chat_events_sync(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    let events = self.load_chat_events_shared_sync(session_id)?;
    self.history_work.owned_event_clones.fetch_add(events.len() as u64, Ordering::Relaxed);
    Ok(events.iter().map(|event| event.as_ref().clone()).collect())
  }

  /// Read the cached event list as an immutable shared snapshot.
  pub fn load_chat_events_shared_sync(&self, session_id: &str) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    self.load_chat_events_shared_locked(session_id, &mut cache)
  }

  /// The cached live events and their cache generation, read under one lock so the pair is consistent.
  pub(crate) fn live_events_with_generation(&self, session_id: &str) -> StoreResult<LiveEventSnapshot> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let events = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    let cached = cache.as_ref().expect("event cache entry was loaded above");
    Ok((cached.generation, Arc::clone(&cached.identity), events))
  }

  /// Load the live events for a recovery fold, checking cancellation between physical NDJSON lines.
  pub(crate) fn live_events_with_generation_until(
    &self,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<LiveEventSnapshot>> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let Some(events) = self.load_chat_events_shared_locked_until(session_id, &mut cache, should_stop)? else {
      return Ok(None);
    };
    let cached = cache.as_ref().expect("event cache entry was loaded above");
    Ok(Some((cached.generation, Arc::clone(&cached.identity), events)))
  }

  /// The cached live events, or the log file's identity while the cache is cold. A cold cache stays cold.
  ///
  /// The identity is read under the session lock that every append holds, so it names a file that holds every event
  /// appended before the read.
  pub(crate) fn live_history(&self, session_id: &str) -> StoreResult<LiveHistory> {
    let cache_entry = self.events_cache_entry(session_id);
    let cache = lock(&cache_entry, "session event cache mutex");
    match cache.as_ref() {
      Some(cached) => {
        #[cfg(test)]
        self.history_reads.fetch_add(1, Ordering::Relaxed);
        Ok(LiveHistory::Cached {
          generation: cached.generation,
          identity: Arc::clone(&cached.identity),
          events: Arc::clone(&cached.events),
        })
      }
      None => Ok(LiveHistory::Cold(FileIdentity::read(&self.chat_events_path(session_id))?)),
    }
  }

  /// Visit the session's events whose type is in `types`, newest first, and stop at the first value `visit` returns.
  ///
  /// The live log is read backward from byte `live_end`, the size an identity stat reported, so the walk sees the
  /// history that identity names. Each archive segment follows whole, newest first. Nothing is cached: the walk holds
  /// one line at a time and parses only the lines whose type it keeps. A fact read from a long history therefore costs
  /// the bytes back to that fact, not the history. The result carries the bytes the walk examined.
  pub(crate) fn visit_chat_facts_from_end<T>(
    &self,
    session_id: &str,
    types: &[&str],
    live_end: u64,
    mut visit: impl FnMut(ChatEvent) -> Option<T>,
  ) -> StoreResult<(Option<T>, u64)> {
    self.history_fact_walks.fetch_add(1, Ordering::Relaxed);
    let live_path = self.chat_events_path(session_id);
    let (value, mut examined) = visit_file_facts_between(&live_path, 0, live_end, types, &mut visit)?;
    if value.is_some() {
      return Ok((value, examined));
    }
    let archives = self.archive_paths(session_id)?;
    let newest_first = archives.iter().rev();
    for archive in newest_first {
      let len = match fs::metadata(archive) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
        Err(error) => return Err(crate::path_error(archive, error)),
      };
      self.history_fact_walk_archives.fetch_add(1, Ordering::Relaxed);
      let (value, bytes) = visit_file_facts_between(archive, 0, len, types, &mut visit)?;
      examined += bytes;
      if value.is_some() {
        return Ok((value, examined));
      }
    }
    Ok((None, examined))
  }

  /// Work done on node histories since the store opened.
  pub fn history_work(&self) -> HistoryWork {
    HistoryWork {
      file_reads: self.history_work.file_reads.load(Ordering::Relaxed),
      file_read_bytes: self.history_work.file_read_bytes.load(Ordering::Relaxed),
      full_folds: self.history_work.full_folds.load(Ordering::Relaxed),
      folded_events: self.history_work.folded_events.load(Ordering::Relaxed),
      owned_event_clones: self.history_work.owned_event_clones.load(Ordering::Relaxed),
      event_history_views: self.history_work.event_history_views.load(Ordering::Relaxed),
      node_state_full_folds: self.history_work.node_state_full_folds.load(Ordering::Relaxed),
      node_state_folded_events: self.history_work.node_state_folded_events.load(Ordering::Relaxed),
      run_event_bytes_read: self.history_work.run_event_bytes_read.load(Ordering::Relaxed),
      stored_events_parsed: self.history_work.stored_events_parsed.load(Ordering::Relaxed),
    }
  }

  /// Read the live event cache from `covered` when its identity still matches, otherwise from the beginning.
  pub fn load_chat_events_delta_sync(
    &self,
    session_id: &str,
    known_generation: Option<u64>,
    covered: usize,
  ) -> StoreResult<ChatEventsDelta> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let _snapshot = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    let cached = cache.as_ref().expect("event cache entry was loaded above");
    let start_index =
      if known_generation == Some(cached.generation) && covered <= cached.events.len() { covered } else { 0 };
    Ok(ChatEventsDelta {
      generation: cached.generation,
      start_index,
      event_count: cached.events.len(),
      events: Arc::clone(&cached.events),
    })
  }

  /// Read archived facts and the live events, sharing the live cache when no archive is present.
  pub fn load_all_facts_shared_sync(&self, session_id: &str) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let live = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    let archive_offset = self.read_archive_offset(session_id)?;
    if archive_offset == 0 {
      return Ok(live);
    }
    let mut events = self.load_archive_range(session_id, 0, archive_offset)?;
    events.extend(live.iter().cloned());
    Ok(Arc::new(events))
  }

  /// Read archived facts and retain the live event cache as a shared segment.
  ///
  /// Task paths that only scan history use this view so an archived prefix does not force a deep clone of every live
  /// JSON value. The fact history returns shared event dictionaries in both its cached and concatenated cases.
  pub fn load_all_facts_view_sync(&self, session_id: &str) -> StoreResult<ChatEventHistory> {
    self.history_work.event_history_views.fetch_add(1, Ordering::Relaxed);
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let live = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    let archive_offset = self.read_archive_offset(session_id)?;
    let archived =
      if archive_offset == 0 { Vec::new() } else { self.load_archive_range(session_id, 0, archive_offset)? };
    Ok(ChatEventHistory { archived, live })
  }

  /// Read one NDJSON file's parsed events in the compact form, blank and malformed lines skipped.
  ///
  /// This parses the run event logs, which the worker transcript folds in place rather than
  /// retaining a second `Value` tree of. The parsed byte count rides the history-work census, the
  /// count the transcript latency tests pin.
  pub fn read_ndjson_compact(&self, path: &Path) -> StoreResult<Vec<ChatEvent>> {
    let events = ndjson::read_file_compact(path)?;
    // The census counts the bytes of the file that holds the log. A log neither file holds contributes none.
    let bytes = run_logs::stored_metadata(path).ok().flatten().map_or(0, |metadata| metadata.size());
    self.history_work.run_event_bytes_read.fetch_add(bytes, Ordering::Relaxed);
    Ok(events)
  }

  /// Read the latest live-log events without priming the event cache. The page is keyed by
  /// `(path, limit)` and `(mtime_ns, size)`, then read by seeking back from EOF in 512 KiB steps, doubling each step
  /// until the lines are in hand.
  pub fn load_chat_events_tail(&self, session_id: &str, limit: usize) -> StoreResult<(Vec<ChatEvent>, usize, bool)> {
    let path = self.chat_events_path(session_id);
    let observed_ns = clock_ns();
    let Some((_, signature)) = file_signature(&path)? else { return Ok((Vec::new(), 0, false)) };
    let key = (path.clone(), limit);
    if let Some((events, total, has_more)) =
      lock(&self.event_read_caches, "event read cache mutex").tail.fresh(&key, signature)
    {
      return Ok((events.as_ref().clone(), total, has_more));
    }
    let total = self.count_chat_event_lines(&path, signature, observed_ns)?;
    let has_more = total > limit;
    if limit == 0 || total == 0 {
      lock(&self.event_read_caches, "event read cache mutex").tail.record_settled(
        key,
        signature,
        observed_ns,
        (Arc::new(Vec::new()), total, has_more),
      );
      return Ok((Vec::new(), total, has_more));
    }
    let take = limit.min(total);
    let (lines, bytes_read) = read_ndjson_tail_lines(&path, take)?;
    let events: Vec<ChatEvent> = lines.iter().filter_map(|line| ndjson::parse_line_compact(line)).collect();
    let events = Arc::new(events);
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      #[cfg(test)]
      {
        caches.tail_bytes_read += bytes_read;
        caches.tail_lines_parsed += lines.len();
      }
      caches.tail.record_settled(key, signature, observed_ns, (Arc::clone(&events), total, has_more));
    }
    #[cfg(not(test))]
    let _ = bytes_read;
    Ok((events.as_ref().clone(), total, has_more))
  }

  /// Read all durable facts, archived segments first and the live log last, composed the way
  /// `task_sessions.fact_history` composes it. The archived count is the total event count minus
  /// the live event count. The archived events are the range read from 0 to that count, and
  /// archive files beyond that count stay unread.
  pub fn load_all_facts(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    let live = self.load_chat_events_sync(session_id)?;
    let total = self.get_chat_event_count_sync(session_id)?;
    let archived_count = total.saturating_sub(live.len());
    if archived_count == 0 {
      return Ok(live);
    }
    let mut events = self.load_chat_events_range(session_id, 0, archived_count)?.0.into_iter().collect::<Vec<_>>();
    events.extend(live);
    Ok(events)
  }

  /// Read the global event-index range `[start, end)` and say whether earlier indices exist.
  ///
  /// Global indices are `archive_offset + line_in_live_file`. With a positive archive offset the live
  /// half numbers physical lines: a blank or a malformed line consumes its index and parses to nothing.
  /// `ndjson.parse_ndjson_range`'s islice shows the same inconsistency on the unarchived cold path. An
  /// unarchived warm cache instead numbers its own parsed-event indices, matching the cached branch.
  pub fn load_chat_events_range(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
  ) -> StoreResult<(Vec<ChatEvent>, bool)> {
    if end <= start {
      return Ok((Vec::new(), start > 0));
    }
    let archive_offset = self.read_archive_offset(session_id)?;
    if end <= archive_offset {
      return Ok((
        self.load_archive_range(session_id, start, end)?.into_iter().map(|event| event.as_ref().clone()).collect(),
        start > 0,
      ));
    }
    if start >= archive_offset {
      let rel_start = start - archive_offset;
      let rel_end = end - archive_offset;
      let events = if archive_offset > 0 {
        let (lines, first_line) = self.live_range_lines(session_id, rel_start)?;
        slice_live_lines(&lines, rel_start.saturating_sub(first_line), rel_end.saturating_sub(first_line))
      } else {
        match self.cached_chat_events(session_id) {
          Some(cached) => cached
            .iter()
            .skip(rel_start)
            .take(rel_end.saturating_sub(rel_start))
            .map(|event| event.as_ref().clone())
            .collect(),
          None => {
            // The tail window answers the newest page without parsing the log's head. A page past that window seeks to
            // the line index's nearest checkpoint. It reads from there, so it costs the lines from that checkpoint
            // rather than every line before the page.
            match self.live_tail_lines_newline_split(session_id, rel_start)? {
              Some(lines) => slice_live_lines(&lines, 0, rel_end.saturating_sub(rel_start)),
              None => {
                let (lines, first_line) = self.live_lines_from_checkpoint(session_id, rel_start, rel_end)?;
                slice_live_lines(&lines, rel_start.saturating_sub(first_line), rel_end.saturating_sub(first_line))
              }
            }
          }
        }
      };
      return Ok((events, start > 0));
    }
    let mut out = self
      .load_archive_range(session_id, start, archive_offset)?
      .into_iter()
      .map(|event| event.as_ref().clone())
      .collect::<Vec<_>>();
    let live_end = end - archive_offset;
    let (lines, first_line) = self.live_range_lines(session_id, 0)?;
    out.extend(slice_live_lines(&lines, first_line, live_end.saturating_sub(first_line)));
    Ok((out, start > 0))
  }

  /// Read `[start, end)` without copying cached live events. Archived histories retain the existing range reader.
  pub fn load_chat_events_shared_range_sync(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
  ) -> StoreResult<SharedChatEventRange> {
    if self.read_archive_offset(session_id)? > 0 {
      let (events, _) = self.load_chat_events_range(session_id, start, end)?;
      let end = events.len();
      return Ok(SharedChatEventRange { events: Arc::new(events.into_iter().map(Arc::new).collect()), range: 0..end });
    }
    match self.live_history(session_id)? {
      LiveHistory::Cached { events, .. } => {
        let range_start = start.min(events.len());
        let range_end = end.min(events.len()).max(range_start);
        Ok(SharedChatEventRange { events, range: range_start..range_end })
      }
      LiveHistory::Cold(_) => {
        let (events, _) = self.load_chat_events_range(session_id, start, end)?;
        let end = events.len();
        Ok(SharedChatEventRange { events: Arc::new(events.into_iter().map(Arc::new).collect()), range: 0..end })
      }
    }
  }

  /// Read one archive's parsed events. The directory and file stats ride the archive memos, which hold 16 entries.
  /// An unreadable file logs and contributes nothing.
  fn read_archive_file(&self, path: &Path, session_id: &str) -> Arc<Vec<SharedChatEvent>> {
    let observed_ns = clock_ns();
    let metadata = match fs::metadata(path) {
      Ok(metadata) => metadata,
      Err(error) => {
        tracing::debug!(session_id, path = %path.display(), error = %error, "archive_read_failed");
        return Arc::new(Vec::new());
      }
    };
    let signature = FileSignature::from_metadata(&metadata);
    if let Some(events) =
      lock(&self.event_read_caches, "event read cache mutex").archive_events.fresh(&path.to_path_buf(), signature)
    {
      return events;
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").archive_file_reads += 1;
    }
    match ndjson::read_file_compact(path) {
      Ok(events) => {
        let events = Arc::new(events.into_iter().map(Arc::new).collect());
        lock(&self.event_read_caches, "event read cache mutex").archive_events.record_settled(
          path.to_path_buf(),
          signature,
          observed_ns,
          Arc::clone(&events),
        );
        events
      }
      Err(error) => {
        tracing::debug!(session_id, path = %path.display(), error = %error, "archive_read_failed");
        Arc::new(Vec::new())
      }
    }
  }

  /// Read one archive file while allowing recovery to discard a cold read when startup is stopped.
  fn read_archive_file_until(
    &self,
    path: &Path,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> Option<Arc<Vec<SharedChatEvent>>> {
    if should_stop() {
      return None;
    }
    let observed_ns = clock_ns();
    let metadata = match fs::metadata(path) {
      Ok(metadata) => metadata,
      Err(error) => {
        tracing::debug!(session_id, path = %path.display(), error = %error, "archive_read_failed");
        return Some(Arc::new(Vec::new()));
      }
    };
    let signature = FileSignature::from_metadata(&metadata);
    if let Some(events) =
      lock(&self.event_read_caches, "event read cache mutex").archive_events.fresh(&path.to_path_buf(), signature)
    {
      return Some(events);
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").archive_file_reads += 1;
    }
    match ndjson::read_file_compact_until(path, should_stop) {
      Ok(Some(events)) => {
        let events = Arc::new(events.into_iter().map(Arc::new).collect());
        lock(&self.event_read_caches, "event read cache mutex").archive_events.record_settled(
          path.to_path_buf(),
          signature,
          observed_ns,
          Arc::clone(&events),
        );
        Some(events)
      }
      Ok(None) => None,
      Err(error) => {
        tracing::debug!(session_id, path = %path.display(), error = %error, "archive_read_failed");
        Some(Arc::new(Vec::new()))
      }
    }
  }

  /// Read the parsed events at global indices `[start, end)` from the archive files in
  /// chronological order, stopping once the covered extent passes `end`.
  pub(crate) fn load_archive_range(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
  ) -> StoreResult<Vec<SharedChatEvent>> {
    let mut events = Vec::new();
    let mut pos = 0usize;
    for path in self.archive_paths(session_id)?.iter() {
      let file_events = self.read_archive_file(path, session_id);
      let file_end = pos + file_events.len();
      if pos < end && file_end > start {
        events.extend(file_events[start.max(pos) - pos..end.min(file_end) - pos].iter().cloned());
      }
      pos = file_end;
      if pos >= end {
        break;
      }
    }
    Ok(events)
  }

  /// Read an archive range for recovery, returning `None` when cancellation interrupts a cold file read.
  pub(crate) fn load_archive_range_until(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Vec<SharedChatEvent>>> {
    if should_stop() {
      return Ok(None);
    }
    let mut events = Vec::new();
    let mut pos = 0usize;
    for path in self.archive_paths(session_id)?.iter() {
      let Some(file_events) = self.read_archive_file_until(path, session_id, should_stop) else {
        return Ok(None);
      };
      let file_end = pos + file_events.len();
      if pos < end && file_end > start {
        events.extend(file_events[start.max(pos) - pos..end.min(file_end) - pos].iter().cloned());
      }
      pos = file_end;
      if pos >= end {
        break;
      }
    }
    Ok(Some(events))
  }

  /// Read the live log as parsed events with one slot per physical line. The range memo holds four
  /// path-keyed entries, extends an append on the same inode, walks backward in 512 KiB windows, and
  /// falls back to a 32 MiB bound. Lines split on universal newlines (`\r\n` and a lone `\r`
  /// terminate a line too). A read failure logs and answers an empty page.
  fn live_range_lines(&self, session_id: &str, rel_start: usize) -> StoreResult<(SharedLiveLines, usize)> {
    let path = self.chat_events_path(session_id);
    let observed_ns = clock_ns();
    let (metadata, signature) = match file_signature(&path) {
      Ok(Some(stat)) => stat,
      Ok(None) => return Ok((Arc::new(Vec::new()), rel_start)),
      Err(error) => {
        tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
        return Ok((Arc::new(Vec::new()), rel_start));
      }
    };
    let size = metadata.len() as usize;
    let inode = metadata.ino();
    let cached = lock(&self.event_read_caches, "event read cache mutex").live_ranges.get(&path);
    if let Some(mut entry) = cached {
      if (entry.mtime_ns != signature.mtime_ns || entry.size != signature.size)
        && entry.inode == inode
        && size >= entry.covered_byte_end
        && entry.ends_on_boundary
      {
        match read_live_range_suffix(&path, entry.covered_byte_end, size) {
          Ok(bytes) => {
            let suffix = parse_universal_newline_lines(&path, &bytes)?;
            #[cfg(test)]
            {
              let mut caches = lock(&self.event_read_caches, "event read cache mutex");
              caches.live_range_bytes_read += bytes.len();
              caches.live_range_lines_parsed += suffix.len();
            }
            let mut lines = entry.lines.as_ref().clone();
            lines.extend(suffix);
            entry.lines = Arc::new(lines);
            entry.mtime_ns = signature.mtime_ns;
            entry.size = signature.size;
            entry.covered_byte_end += bytes.len();
            entry.ends_on_boundary = bytes.is_empty() || bytes.ends_with(b"\n") || bytes.ends_with(b"\r");
            lock(&self.event_read_caches, "event read cache mutex").store_live_range(
              path.clone(),
              observed_ns,
              entry.clone(),
            );
          }
          Err(error) => {
            tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
            return Ok((Arc::new(Vec::new()), rel_start));
          }
        }
      }
      if entry.mtime_ns == signature.mtime_ns && entry.size == signature.size {
        if rel_start >= entry.first_line_index {
          return Ok((Arc::clone(&entry.lines), entry.first_line_index));
        }
        if rel_start > 0 {
          let count = entry.first_line_index - rel_start;
          if let Some(walk) = walk_tail_line_texts(&path, entry.covered_byte_start, count)? {
            let prefix = parse_text_lines(&path, walk.lines)?;
            #[cfg(test)]
            {
              let mut caches = lock(&self.event_read_caches, "event read cache mutex");
              caches.live_range_bytes_read += walk.bytes_read;
              caches.live_range_lines_parsed += prefix.len();
            }
            #[cfg(not(test))]
            let _ = walk.bytes_read;
            let mut lines = prefix;
            lines.extend(entry.lines.iter().cloned());
            let covered = LiveRangeMemo {
              mtime_ns: entry.mtime_ns,
              size: entry.size,
              inode: entry.inode,
              lines: Arc::new(lines),
              covered_byte_end: entry.covered_byte_end,
              ends_on_boundary: entry.ends_on_boundary,
              first_line_index: rel_start,
              covered_byte_start: walk.byte_start,
            };
            let result = Arc::clone(&covered.lines);
            lock(&self.event_read_caches, "event read cache mutex").store_live_range(
              path.clone(),
              observed_ns,
              covered,
            );
            return Ok((result, rel_start));
          }
        }
      }
    }

    if rel_start > 0 {
      let total = self.count_chat_event_lines(&path, signature, observed_ns)?;
      let after = file_signature(&path)?;
      if after.is_some_and(|(_, after_signature)| after_signature == signature) {
        let count = total.saturating_sub(rel_start);
        if let Some(walk) = walk_tail_line_texts(&path, size, count)? {
          let lines = Arc::new(parse_text_lines(&path, walk.lines)?);
          #[cfg(test)]
          {
            let mut caches = lock(&self.event_read_caches, "event read cache mutex");
            caches.live_range_bytes_read += walk.bytes_read;
            caches.live_range_lines_parsed += lines.len();
          }
          #[cfg(not(test))]
          let _ = walk.bytes_read;
          let entry = LiveRangeMemo {
            mtime_ns: signature.mtime_ns,
            size: signature.size,
            inode,
            lines: lines.clone(),
            covered_byte_end: size,
            ends_on_boundary: walk.ends_on_boundary,
            first_line_index: rel_start,
            covered_byte_start: walk.byte_start,
          };
          lock(&self.event_read_caches, "event read cache mutex").store_live_range(path, observed_ns, entry);
          return Ok((lines, rel_start));
        }
      }
    }

    let bytes = match fs::read(&path) {
      Ok(bytes) => bytes,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((Arc::new(Vec::new()), rel_start)),
      Err(error) => {
        tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
        return Ok((Arc::new(Vec::new()), rel_start));
      }
    };
    let lines = Arc::new(parse_universal_newline_lines(&path, &bytes)?);
    #[cfg(test)]
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      caches.live_range_bytes_read += bytes.len();
      caches.live_range_lines_parsed += lines.len();
    }
    let ends_on_boundary = bytes.is_empty() || bytes.ends_with(b"\n") || bytes.ends_with(b"\r");
    let entry = LiveRangeMemo {
      mtime_ns: signature.mtime_ns,
      size: signature.size,
      inode,
      lines: Arc::clone(&lines),
      covered_byte_end: bytes.len(),
      ends_on_boundary,
      first_line_index: 0,
      covered_byte_start: 0,
    };
    lock(&self.event_read_caches, "event read cache mutex").store_live_range(path, observed_ns, entry);
    Ok((lines, 0))
  }

  /// The live log's physical lines `[first_line, end)` as parsed events, one slot per line, split on `\n` only — the
  /// domain `ndjson.parse_ndjson_range` numbers on the unarchived cold path.
  ///
  /// The read starts at the line index's nearest checkpoint at or before `first_line`. So a page far inside a long log
  /// costs the lines from that checkpoint, not the log's head. On the mock home's 144 MB log, a page 50,000 lines in
  /// reads at most one stride of lines before the page, instead of the 50,000 before it. The lines between that
  /// checkpoint and the page are read past without parsing, because the caller discards them. A line's index matches
  /// the whole-file read's, because the split is the same `\n` one. A final line without a terminator is still a line.
  /// The returned pair carries the index of the first line returned.
  fn live_lines_from_checkpoint(
    &self,
    session_id: &str,
    first_line: usize,
    end: usize,
  ) -> StoreResult<(SharedLiveLines, usize)> {
    let path = self.chat_events_path(session_id);
    let observed_ns = clock_ns();
    let Some((_, signature)) = file_signature(&path)? else { return Ok((Arc::new(Vec::new()), first_line)) };
    let index = self.live_line_index(&path, signature, observed_ns)?;
    let (checkpoint_line, checkpoint_byte) = index.checkpoint_at(first_line);
    let file = match fs::File::open(&path) {
      Ok(file) => file,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        return Ok((Arc::new(Vec::new()), checkpoint_line));
      }
      Err(error) => return Err(crate::path_error(&path, error)),
    };
    let mut reader = std::io::BufReader::new(file);
    reader.seek(SeekFrom::Start(checkpoint_byte)).map_err(|error| crate::path_error(&path, error))?;
    let mut lines = Vec::with_capacity(end.saturating_sub(first_line).min(1024));
    let mut line = Vec::new();
    let mut bytes_read = 0;
    let mut line_index = checkpoint_line;
    while line_index < end {
      line.clear();
      let read =
        std::io::BufRead::read_until(&mut reader, b'\n', &mut line).map_err(|error| crate::path_error(&path, error))?;
      if read == 0 {
        break;
      }
      bytes_read += read;
      if line_index < first_line {
        // The page's own first line has not arrived yet, and this line is before it: the caller discards it.
        line_index += 1;
        continue;
      }
      if line.last() == Some(&b'\n') {
        line.pop();
      }
      lines.push(ndjson::parse_line_compact(&line).map(Arc::new));
      line_index += 1;
    }
    #[cfg(test)]
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      caches.live_range_bytes_read += bytes_read;
      caches.live_range_lines_parsed += lines.len();
    }
    #[cfg(not(test))]
    let _ = bytes_read;
    Ok((Arc::new(lines), first_line))
  }

  /// The log's line index, through the count memo that every line count already reads.
  fn live_line_index(&self, path: &Path, signature: FileSignature, observed_ns: i128) -> StoreResult<LineIndex> {
    self.line_index(path, signature, observed_ns)
  }

  /// The live log's physical lines from `first_line` to its end, parsed with one slot per line, or `None` when the tail
  /// window does not hold them.
  ///
  /// The page a reader opens first is the one that ends at the log's end. Reading the tail therefore answers it without
  /// the whole log. On the 144 MB mock-home log, that parse is 386 ms of the request, and the tail window is 512 KiB.
  /// The `\n` split keeps the blank lines the whole-file read keeps, so a line's index is the same either way. A page
  /// the line index places before the window's first byte cannot be held by it. That case returns without the read.
  ///
  /// The count names how many lines the tail holds, so an append between the count and the read would shift which lines
  /// the window returns. The signature the count was taken under is checked again after the read. A log that moved
  /// falls back to [`Self::live_lines_from_checkpoint`], whose byte names the line the read starts at.
  fn live_tail_lines_newline_split(
    &self,
    session_id: &str,
    first_line: usize,
  ) -> StoreResult<Option<Vec<Option<Arc<ChatEvent>>>>> {
    let path = self.chat_events_path(session_id);
    let observed_ns = clock_ns();
    let Some((metadata, signature)) = file_signature(&path)? else { return Ok(None) };
    let index = self.line_index(&path, signature, observed_ns)?;
    // The window starts inside a line, and the read drops that line. The window therefore holds the page only when the
    // page's first line starts after the window does. A checkpoint of a later line starts after that line does. So one
    // at or before the window start proves the page is outside it, without the 512 KiB read.
    let window_start = metadata.len().saturating_sub(TAIL_WINDOW_SIZE as u64);
    if let Some((_, byte)) = index.checkpoint_after(first_line)
      && byte <= window_start
    {
      return Ok(None);
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").tail_window_reads += 1;
    }
    let total = index.count;
    let Some((lines, bytes_read)) =
      read_ndjson_tail_physical_lines(&path, metadata.len(), total.saturating_sub(first_line))?
    else {
      return Ok(None);
    };
    let unchanged = file_signature(&path)?.is_some_and(|(_, after)| after == signature);
    if !unchanged {
      return Ok(None);
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").live_range_bytes_read += bytes_read;
    }
    #[cfg(not(test))]
    let _ = bytes_read;
    Ok(Some(lines.into_iter().map(|line| ndjson::parse_line_compact(&line).map(Arc::new)).collect()))
  }

  /// Return the total event-index extent, using parsed cache length or physical live lines.
  pub fn get_chat_event_count_sync(&self, session_id: &str) -> StoreResult<usize> {
    let offset = self.read_archive_offset(session_id)?;
    if let Some(events) = self.cached_chat_events(session_id) {
      return Ok(offset + events.len());
    }
    let path = self.chat_events_path(session_id);
    let observed_ns = clock_ns();
    let Some((_, signature)) = file_signature(&path)? else { return Ok(offset) };
    Ok(offset + self.count_chat_event_lines(&path, signature, observed_ns)?)
  }

  /// Count physical lines through the 64-entry `(mtime_ns, size)` count memo. `observed_ns` is the clock reading taken
  /// before the stat that produced `signature`.
  fn count_chat_event_lines(&self, path: &Path, signature: FileSignature, observed_ns: i128) -> StoreResult<usize> {
    Ok(self.line_index(path, signature, observed_ns)?.count)
  }

  /// The log's line count and checkpoints, through the 64-entry `(mtime_ns, size)` count memo.
  ///
  /// A page's first open of a session counts the session's whole log. The mock home's largest log is 144 MB, and that
  /// read costs 30 ms of the open, single-threaded. A log over [`PARALLEL_COUNT_MIN_BYTES`] is counted in contiguous
  /// ranges at once, one range per core up to [`MAX_COUNT_CORES`]. Ranges can be counted independently because the
  /// count is one sum of newline bytes, and a range boundary never changes it. The scan that counts the newlines also
  /// records where every [`LINE_INDEX_STRIDE`]-th line starts. So a page far inside the log seeks there instead of
  /// reading the head.
  fn line_index(&self, path: &Path, signature: FileSignature, observed_ns: i128) -> StoreResult<LineIndex> {
    if let Some(index) =
      lock(&self.event_read_caches, "event read cache mutex").count.fresh(&path.to_path_buf(), signature)
    {
      return Ok(index);
    }
    let file = match fs::File::open(path) {
      Ok(file) => file,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        return Ok(LineIndex { count: 0, checkpoints: vec![(0, 0)] });
      }
      Err(error) => return Err(crate::path_error(path, error)),
    };
    let ranges = if signature.size >= PARALLEL_COUNT_MIN_BYTES {
      let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
      let filled = usize::try_from(signature.size / PARALLEL_COUNT_RANGE_BYTES).unwrap_or(usize::MAX);
      cores.min(MAX_COUNT_CORES).min(filled).max(1)
    } else {
      1
    };
    let (index, bytes_read) = count_lines_in_ranges(&file, signature.size, ranges, path)?;
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      #[cfg(test)]
      {
        caches.count_bytes_read += bytes_read;
      }
      #[cfg(not(test))]
      let _ = bytes_read;
      caches.count.record_settled(path.to_path_buf(), signature, observed_ns, index.clone());
    }
    Ok(index)
  }

  /// Discard the parsed live-log cache after a rewrite.
  pub fn clear_chat_events_cache(&self, session_id: &str) {
    self.note_history_change();
    let cache_entry = lock(&self.events_cache, "event cache mutex").get(session_id).cloned();
    let Some(cache_entry) = cache_entry else { return };
    let mut cache = lock(&cache_entry, "session event cache mutex");
    *cache = None;
    lock(&self.event_cache_ledger, "event cache ledger mutex").forget(session_id);
  }

  /// Count one live-history change: a write this store attempted, or one a caller announced by clearing the parsed cache.
  pub(crate) fn note_history_change(&self) {
    self.history_changes.fetch_add(1, Ordering::Relaxed);
  }

  /// The number of live-history changes this store knows since it opened.
  pub(crate) fn history_changes(&self) -> u64 {
    self.history_changes.load(Ordering::Relaxed)
  }

  /// Drop a node's parsed live events and folded facts after a node pass releases its local references.
  ///
  /// The per-session cache entry stays in the map. An append or cold read that holds its lock keeps its exclusion,
  /// so the next read sees every event that the file holds. The node's task state stays keyed by the log file's identity
  /// when a fold covers the whole cached list (see [`Store::seal_node_state`]). The run-facts memo releases the dropped
  /// list and keeps its facts under the list's identity, so a later reload has a new key.
  pub fn evict_recovery_history(&self, session_id: &str) {
    let cache_entry = lock(&self.events_cache, "event cache mutex").get(session_id).cloned();
    match cache_entry {
      Some(cache_entry) => {
        let mut cache = lock(&cache_entry, "session event cache mutex");
        self.evict_cached_events(session_id, &mut cache);
      }
      None => {
        self.seal_node_state(session_id, None);
        self.seal_node_facts(session_id, None);
      }
    }
  }

  fn load_chat_events_shared_locked(
    &self,
    session_id: &str,
    cache: &mut Option<CachedChatEvents>,
  ) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    #[cfg(test)]
    self.history_reads.fetch_add(1, Ordering::Relaxed);
    if let Some(cached) = cache.as_ref() {
      return Ok(Arc::clone(&cached.events));
    }
    let events =
      Arc::new(self.read_chat_events_file(&self.chat_events_path(session_id))?.into_iter().map(Arc::new).collect());
    *cache = Some(CachedChatEvents {
      generation: self.next_events_cache_generation(),
      identity: Arc::new(()),
      events: Arc::clone(&events),
    });
    self.cached_events_changed(session_id, events.len());
    Ok(events)
  }

  fn load_chat_events_shared_locked_until(
    &self,
    session_id: &str,
    cache: &mut Option<CachedChatEvents>,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<Vec<SharedChatEvent>>>> {
    #[cfg(test)]
    self.history_reads.fetch_add(1, Ordering::Relaxed);
    if let Some(cached) = cache.as_ref() {
      return Ok(Some(Arc::clone(&cached.events)));
    }
    let Some(events) = self.read_chat_events_file_until(&self.chat_events_path(session_id), should_stop)? else {
      return Ok(None);
    };
    let events = Arc::new(events.into_iter().map(Arc::new).collect());
    *cache = Some(CachedChatEvents {
      generation: self.next_events_cache_generation(),
      identity: Arc::new(()),
      events: Arc::clone(&events),
    });
    self.cached_events_changed(session_id, events.len());
    Ok(Some(events))
  }

  fn read_chat_events_file_until(
    &self,
    path: &Path,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Vec<ChatEvent>>> {
    self.history_work.file_reads.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    if let Some(hook) = lock(&self.event_read_hook, "event read hook mutex").clone() {
      hook();
    }
    let started = Instant::now();
    let read = ndjson::read_file_compact_sized_until(path, should_stop);
    self.log_whole_log_load(path, started);
    let (events, bytes) = read?;
    self.history_work.file_read_bytes.fetch_add(bytes, Ordering::Relaxed);
    Ok(events)
  }

  pub(crate) fn read_chat_events_file(&self, path: &Path) -> StoreResult<Vec<ChatEvent>> {
    Ok(self.read_chat_events_file_until(path, &mut || false)?.expect("a read that no stop request ends returns events"))
  }

  /// Logs a whole-log chat-events load of [`WHOLE_LOG_LOGGED_BYTES`] or more with its file, size, wall time and the
  /// parsed-log cache's totals as the load found them, so a slow boot names the log it waited on and the cache's growth
  /// shows against the server's memory. One line per large load. Grepping the event name counts them.
  fn log_whole_log_load(&self, path: &Path, started: Instant) {
    let bytes = std::fs::metadata(path).map(|metadata| metadata.len()).unwrap_or(0);
    if bytes >= WHOLE_LOG_LOGGED_BYTES {
      let (cached_sessions, cached_events) = self.events_cache_totals();
      tracing::info!(
        target: STORE_LOG_TARGET,
        path = %path.display(),
        bytes,
        elapsed_ms = started.elapsed().as_millis() as u64,
        cached_sessions,
        cached_events,
        "chat_events_file_read"
      );
    }
  }

  pub(crate) fn cached_chat_events(&self, session_id: &str) -> Option<Arc<Vec<SharedChatEvent>>> {
    let cache_entry = lock(&self.events_cache, "event cache mutex").get(session_id).cloned()?;
    let cache = lock(&cache_entry, "session event cache mutex");
    cache.as_ref().map(|cached| Arc::clone(&cached.events))
  }

  pub(crate) fn read_archive_offset(&self, session_id: &str) -> StoreResult<usize> {
    if let Some(meta) = lock(&self.metadata_cache, "metadata cache mutex").get(session_id) {
      return Ok(meta.value.archive_offset.max(0) as usize);
    }
    // A missing metadata.json has no archive; one that cannot be read or parsed fails the read, because folding
    // without its archive would answer a different history.
    let meta = self.read_metadata_fresh(session_id)?;
    Ok(meta.map_or(0, |meta| meta.archive_offset.max(0) as usize))
  }

  /// The session's archive files in chronological (filename) order, memoized on the archive directory's
  /// `(mtime_ns, size)`.
  pub(crate) fn archive_paths(&self, session_id: &str) -> StoreResult<Arc<Vec<PathBuf>>> {
    let dir = layout::archives_dir(&self.session_dir(session_id));
    let observed_ns = clock_ns();
    let metadata = match fs::metadata(&dir) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
      Err(error) => return Err(crate::path_error(&dir, error)),
    };
    let signature = FileSignature::from_metadata(&metadata);
    if let Some(paths) = lock(&self.event_read_caches, "event read cache mutex").archive_paths.fresh(&dir, signature) {
      return Ok(paths);
    }
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
      Err(error) => return Err(crate::path_error(&dir, error)),
    };
    let mut paths = Vec::new();
    for entry in entries {
      let entry = entry.map_err(|error| crate::path_error(&dir, error))?;
      if is_chat_events_archive(&entry.file_name().to_string_lossy()) {
        paths.push(entry.path());
      }
    }
    paths.sort();
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").archive_dir_walks += 1;
    }
    let paths = Arc::new(paths);
    lock(&self.event_read_caches, "event read cache mutex").archive_paths.record_settled(
      dir,
      signature,
      observed_ns,
      Arc::clone(&paths),
    );
    Ok(paths)
  }

  /// Read a live event file into the shared cache from Tokio's blocking pool.
  pub(crate) async fn load_chat_events_shared_async(&self, session_id: &str) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    let cache_entry = self.events_cache_entry(session_id);
    let path = self.chat_events_path(session_id);
    let generation = self.next_events_cache_generation.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    let read_hook = lock(&self.event_read_hook, "event read hook mutex").clone();
    let ledger = Arc::clone(&self.event_cache_ledger);
    let ledger_session = session_id.to_string();
    let (events, read_bytes) = tokio::task::spawn_blocking(move || {
      let mut cache = lock(&cache_entry, "session event cache mutex");
      if let Some(cached) = cache.as_ref() {
        return Ok::<_, StoreError>((Arc::clone(&cached.events), None));
      }
      #[cfg(test)]
      if let Some(hook) = read_hook {
        hook();
      }
      let (events, bytes) = ndjson::read_file_compact_sized_until(&path, &mut || false)?;
      let events: Arc<Vec<SharedChatEvent>> =
        Arc::new(events.expect("a read that no stop request ends returns events").into_iter().map(Arc::new).collect());
      *cache = Some(CachedChatEvents { generation, identity: Arc::new(()), events: Arc::clone(&events) });
      lock(&ledger, "event cache ledger mutex").record(&ledger_session, events.len());
      Ok((events, Some(bytes)))
    })
    .await
    .map_err(|error| StoreError::new(error.to_string()))??;
    if let Some(bytes) = read_bytes {
      self.history_work.file_reads.fetch_add(1, Ordering::Relaxed);
      self.history_work.file_read_bytes.fetch_add(bytes, Ordering::Relaxed);
      // The entry lock is released here, so the bound may evict other sessions.
      self.keep_event_cache_within_bound(session_id);
    }
    Ok(events)
  }
}

/// Take the physical-line slots in `[start, end)`, dropping the slots that parsed to nothing.
fn slice_live_lines(lines: &[Option<Arc<ChatEvent>>], start: usize, end: usize) -> Vec<ChatEvent> {
  lines.iter().skip(start).take(end.saturating_sub(start)).flatten().map(|event| (**event).clone()).collect()
}

/// The smallest log whose line count is split across the host's cores. A smaller log counts faster than the cores it
/// would start.
const PARALLEL_COUNT_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// The fewest bytes one core's range holds, so a log just over the split's size does not start cores it cannot fill.
const PARALLEL_COUNT_RANGE_BYTES: u64 = 2 * 1024 * 1024;

/// The most cores one count uses: past this many the count is bound by memory bandwidth, not by the cores.
const MAX_COUNT_CORES: usize = 8;

/// The bytes one core counts at a time.
const COUNT_CHUNK_BYTES: usize = 256 * 1024;

/// The line index of the `len`-byte `file`, split across `ranges` contiguous ranges, and the bytes read.
///
/// The sum of newline bytes over the ranges is the file's count, because a range boundary never moves a newline. The
/// file's last byte decides whether an unterminated final line adds one. Each range names the byte after every
/// [`LINE_INDEX_STRIDE`]-th newline it reads, counting from its own first newline. The ranges meet at byte boundaries
/// that need not fall on line starts. So the checkpoints of one range can sit up to a stride apart from its
/// neighbour's. Every one of them still starts a line.
fn count_lines_in_ranges(file: &fs::File, len: u64, ranges: usize, path: &Path) -> StoreResult<(LineIndex, usize)> {
  if ranges < 2 || len == 0 {
    return count_lines_in_one_read(file, len, path);
  }
  let per = len.div_ceil(u64::try_from(ranges).expect("the range count fits u64"));
  let counts = std::thread::scope(|scope| {
    let handles = (0..ranges)
      .map(|index| {
        let start = u64::try_from(index).expect("the range index fits u64") * per;
        let end = (start + per).min(len);
        scope.spawn(move || count_newlines_in_range(file, start, end))
      })
      .collect::<Vec<_>>();
    handles
      .into_iter()
      .map(|handle| handle.join().expect("a count range does not panic"))
      .collect::<Vec<std::io::Result<NewlineScan>>>()
  });
  let mut total = 0usize;
  let mut bytes_read = 0usize;
  let mut checkpoints = vec![(0, 0)];
  for scan in counts {
    let scan = scan.map_err(|error| crate::path_error(path, error))?;
    let numbered_checkpoints = scan.checkpoints.iter().enumerate();
    for (k, byte) in numbered_checkpoints {
      checkpoints.push((total + k * LINE_INDEX_STRIDE + 1, *byte));
    }
    total += scan.count;
    bytes_read += scan.bytes;
  }
  if last_byte_of(file, len, path)?.is_some_and(|byte| byte != b'\n') {
    total += 1;
  }
  Ok((LineIndex { count: total, checkpoints }, bytes_read))
}

/// One range's newlines: how many it read, the bytes it read, and the byte after every [`LINE_INDEX_STRIDE`]-th
/// newline counted from the range's first.
struct NewlineScan {
  count: usize,
  bytes: usize,
  checkpoints: Vec<u64>,
}

/// The newlines in the `start..end` byte range of `file`.
fn count_newlines_in_range(file: &fs::File, start: u64, end: u64) -> std::io::Result<NewlineScan> {
  use std::os::unix::fs::FileExt;

  let mut chunk = vec![0u8; COUNT_CHUNK_BYTES];
  let mut position = start;
  let mut scan = NewlineScan { count: 0, bytes: 0, checkpoints: Vec::new() };
  while position < end {
    let want =
      usize::try_from((end - position).min(u64::try_from(COUNT_CHUNK_BYTES).expect("a chunk length fits u64")))
        .expect("a chunk length fits usize");
    let read = file.read_at(&mut chunk[..want], position)?;
    if read == 0 {
      break;
    }
    for offset in memchr_iter(b'\n', &chunk[..read]) {
      if scan.count.is_multiple_of(LINE_INDEX_STRIDE) {
        scan.checkpoints.push(position + u64::try_from(offset).expect("an offset fits u64") + 1);
      }
      scan.count += 1;
    }
    position += u64::try_from(read).expect("a read length fits u64");
  }
  scan.bytes = usize::try_from(position - start).expect("the read range fits usize");
  Ok(scan)
}

/// The line index of the whole `len`-byte `file` read into one buffer, and the bytes read.
fn count_lines_in_one_read(file: &fs::File, len: u64, path: &Path) -> StoreResult<(LineIndex, usize)> {
  use std::os::unix::fs::FileExt;

  let mut chunk = vec![0u8; 1024 * 1024];
  let mut total = 0usize;
  let mut bytes_read = 0usize;
  let mut last_byte = None;
  let mut checkpoints = vec![(0, 0)];
  while u64::try_from(bytes_read).expect("a read length fits u64") < len {
    let remaining = len - u64::try_from(bytes_read).expect("a read length fits u64");
    let want = usize::try_from(remaining.min(COUNT_CHUNK_BYTES as u64)).expect("a chunk length fits usize");
    let offset = u64::try_from(bytes_read).expect("a read length fits u64");
    let read = file.read_at(&mut chunk[..want], offset).map_err(|error| crate::path_error(path, error))?;
    if read == 0 {
      break;
    }
    let bytes = &chunk[..read];
    for newline in memchr_iter(b'\n', bytes) {
      if total.is_multiple_of(LINE_INDEX_STRIDE) {
        checkpoints.push((total + 1, offset + u64::try_from(newline).expect("an offset fits u64") + 1));
      }
      total += 1;
    }
    last_byte = bytes.last().copied();
    bytes_read += read;
  }
  if last_byte.is_some_and(|byte| byte != b'\n') {
    total += 1;
  }
  Ok((LineIndex { count: total, checkpoints }, bytes_read))
}

/// The file's last byte, or `None` when the file is empty.
fn last_byte_of(file: &fs::File, len: u64, path: &Path) -> StoreResult<Option<u8>> {
  use std::os::unix::fs::FileExt;

  if len == 0 {
    return Ok(None);
  }
  let mut byte = [0u8; 1];
  let read = file.read_at(&mut byte, len - 1).map_err(|error| crate::path_error(path, error))?;
  Ok((read == 1).then_some(byte[0]))
}

/// Visit one NDJSON file's lines whose type is in `types`, newest first, from byte `end` back to byte `floor`.
///
/// `floor` is a line boundary: 0 for a whole file, or the size a boot proof saved for a log that has grown since. The
/// result carries the bytes the walk examined, from `end` down to its lowest byte.
///
/// The mapped walk uses mmap and rfind, keeping its line order and early stop. It lets the kernel fault the
/// pages it crosses instead of issuing one read per chunk.
pub(crate) fn visit_file_facts_between<T>(
  path: &Path,
  floor: u64,
  end: u64,
  types: &[&str],
  visit: &mut impl FnMut(ChatEvent) -> Option<T>,
) -> StoreResult<(Option<T>, u64)> {
  let Some(map) = open_fact_file(path)? else { return Ok((None, 0)) };
  let mut walk = ReverseFactLines::new(&map, floor, end);
  let value = visit_reverse_fact_lines(&mut walk, types, visit);
  Ok((value, walk.examined()))
}

pub(crate) fn open_fact_file(path: &Path) -> StoreResult<Option<fsutil::FileBytes>> {
  match fsutil::read_or_map_file(path) {
    Ok(map) => Ok(map),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(crate::path_error(path, error)),
  }
}

pub(crate) struct ReverseFactLines<'a> {
  bytes: &'a [u8],
  pos: usize,
  /// The lowest byte the walk reads: a line boundary, or 0 for a whole file.
  floor: usize,
  /// The byte the walk starts from, with `end` clamped to the file's length.
  top: usize,
  #[cfg(test)]
  lowest: usize,
}

impl<'a> ReverseFactLines<'a> {
  pub(crate) fn new(bytes: &'a [u8], floor: u64, end: u64) -> Self {
    let top = usize::try_from(end.min(bytes.len() as u64)).expect("a mapped file offset fits in usize");
    let floor = usize::try_from(floor).expect("a mapped file offset fits in usize");
    Self {
      bytes,
      pos: top,
      floor,
      top,
      #[cfg(test)]
      lowest: bytes.len(),
    }
  }

  pub(crate) fn next_line(&mut self) -> Option<&'a [u8]> {
    while self.pos > self.floor {
      let pos = self.pos;
      let newline = memchr::memrchr(b'\n', &self.bytes[self.floor..pos]).map(|index| self.floor + index);
      let start = newline.map_or(self.floor, |index| index + 1);
      if start == pos {
        // A trailing or doubled newline leaves an empty segment, which the reader also skips.
        let newline = newline.unwrap_or(self.floor);
        #[cfg(test)]
        {
          self.lowest = self.lowest.min(newline);
        }
        self.pos = newline;
        continue;
      }
      #[cfg(test)]
      {
        self.lowest = self.lowest.min(newline.unwrap_or(self.floor));
      }
      self.pos = newline.unwrap_or(self.floor);
      return Some(&self.bytes[start..pos]);
    }
    None
  }

  /// The bytes the walk has examined: from its start down to its lowest byte.
  fn examined(&self) -> u64 {
    (self.top - self.pos) as u64
  }

  #[cfg(test)]
  fn mapped_span(&self) -> usize {
    mapped_span(self.bytes.len(), self.lowest, self.top)
  }
}

fn visit_reverse_fact_lines<T>(
  walk: &mut ReverseFactLines<'_>,
  types: &[&str],
  visit: &mut impl FnMut(ChatEvent) -> Option<T>,
) -> Option<T> {
  while let Some(line) = walk.next_line() {
    if let Some(value) = visit_line_facts(line, types, visit) {
      return Some(value);
    }
  }
  None
}

#[cfg(test)]
fn visit_file_facts_from_end_with_span<T>(
  path: &Path,
  end: u64,
  types: &[&str],
  visit: &mut impl FnMut(ChatEvent) -> Option<T>,
) -> StoreResult<(Option<T>, usize)> {
  let Some(map) = open_fact_file(path)? else { return Ok((None, 0)) };
  let mut walk = ReverseFactLines::new(&map, 0, end);
  let value = visit_reverse_fact_lines(&mut walk, types, visit);
  Ok((value, walk.mapped_span()))
}

/// Visit one line when its type is in `types`. A line whose first bytes prove another type is skipped unparsed.
fn visit_line_facts<T>(line: &[u8], types: &[&str], visit: &mut impl FnMut(ChatEvent) -> Option<T>) -> Option<T> {
  let head = &line[..line.len().min(TYPE_HEAD_PROOF_BYTES)];
  if type_head_verdict(head, types) == Some(false) {
    return None;
  }
  let event = ndjson::parse_line_compact(line)?;
  let event_type = event.get("type").and_then(CompactValue::as_str)?;
  if !types.contains(&event_type) {
    return None;
  }
  visit(event)
}

#[cfg(test)]
fn mapped_span(file_len: usize, lowest: usize, scan_end: usize) -> usize {
  if scan_end == 0 || lowest == file_len {
    return 0;
  }
  let page_bytes = usize::try_from(fsutil::page_bytes()).expect("a page size fits in usize");
  let page_start = (lowest / page_bytes) * page_bytes;
  let page_end = (((scan_end - 1) / page_bytes) + 1) * page_bytes;
  page_end.min(file_len) - page_start
}

/// `Some(false)` when the `type` string that the head's first bytes serialize is not one of `types`. `None` when the
/// head cannot prove it (a string that runs past the head, or an escape).
pub(crate) fn type_head_verdict(head: &[u8], types: &[&str]) -> Option<bool> {
  let (event_type, _) = if head.starts_with(b"{\"type\"") {
    string_value_after_key(head, b"{\"type\"".len())?
  } else if head.starts_with(b"{\"id\"") {
    let (_, after_id) = string_value_after_key(head, b"{\"id\"".len())?;
    if head.get(after_id) != Some(&b',') {
      return None;
    }
    let mut type_key = after_id + 1;
    while head.get(type_key).is_some_and(u8::is_ascii_whitespace) {
      type_key += 1;
    }
    if !head[type_key..].starts_with(b"\"type\"") {
      return None;
    }
    string_value_after_key(head, type_key + b"\"type\"".len())?
  } else {
    return None;
  };
  Some(types.iter().any(|candidate| candidate.as_bytes() == event_type))
}

fn string_value_after_key(head: &[u8], mut cursor: usize) -> Option<(&[u8], usize)> {
  while head.get(cursor).is_some_and(|byte| matches!(byte, b' ' | b'\t')) {
    cursor += 1;
  }
  if head.get(cursor) != Some(&b':') {
    return None;
  }
  cursor += 1;
  while head.get(cursor).is_some_and(|byte| matches!(byte, b' ' | b'\t')) {
    cursor += 1;
  }
  if head.get(cursor) != Some(&b'"') {
    return None;
  }
  let start = cursor + 1;
  let tail = head.get(start..)?;
  let end = tail.iter().position(|byte| *byte == b'"')?;
  let value = &tail[..end];
  if value.contains(&b'\\') {
    return None;
  }
  Some((value, start + end + 1))
}

/// The last `take` physical lines of a log, split on `\n` only, or `None` when the tail window does not hold them.
///
/// The first line of the window is dropped because the window may start inside it. A window that starts on a line
/// boundary loses one whole line to that rule, which only makes the caller's fallback likelier. A trailing newline
/// leaves no line of its own, as in the whole-file read.
fn read_ndjson_tail_physical_lines(
  path: &Path,
  file_size: u64,
  take: usize,
) -> StoreResult<Option<(Vec<Vec<u8>>, usize)>> {
  if take == 0 {
    return Ok(Some((Vec::new(), 0)));
  }
  if file_size <= TAIL_WINDOW_SIZE as u64 {
    return Ok(None);
  }
  let mut file = fs::File::open(path).map_err(|error| crate::path_error(path, error))?;
  file.seek(SeekFrom::Start(file_size - TAIL_WINDOW_SIZE as u64)).map_err(|error| crate::path_error(path, error))?;
  let mut window = Vec::with_capacity(TAIL_WINDOW_SIZE);
  file.read_to_end(&mut window).map_err(|error| crate::path_error(path, error))?;
  let mut lines: Vec<&[u8]> = window.split(|byte| *byte == b'\n').skip(1).collect();
  if window.ends_with(b"\n") {
    lines.pop();
  }
  if lines.len() < take {
    return Ok(None);
  }
  let bytes_read = window.len();
  Ok(Some((lines[lines.len() - take..].iter().map(|line| line.to_vec()).collect(), bytes_read)))
}

/// The last `take` non-blank lines of a log, split on `\n`, or every such line when the log holds fewer.
///
/// The read starts at the end of the file and steps back one `TAIL_WINDOW_SIZE` window, then a step twice the size of
/// the last, until the bytes it holds contain `take` such lines or the start of the file is reached. The bytes read
/// therefore grow with the lines returned, not with the log size. Returns the lines and the bytes read.
fn read_ndjson_tail_lines(path: &Path, take: usize) -> StoreResult<(Vec<Vec<u8>>, usize)> {
  read_ndjson_tail_lines_from_step(path, take, TAIL_WINDOW_SIZE)
}

/// `read_ndjson_tail_lines` with its first step given, so a test can cross every step boundary in a small log.
fn read_ndjson_tail_lines_from_step(path: &Path, take: usize, first_step: usize) -> StoreResult<(Vec<Vec<u8>>, usize)> {
  let io_error = |error: std::io::Error| crate::path_error(path, error);
  let mut file = fs::File::open(path).map_err(io_error)?;
  // The end is the file's length when the read opens it. A rewrite replaces the log by rename, so this handle keeps
  // reading the one file that its end names.
  let mut start = file.seek(SeekFrom::End(0)).map_err(io_error)?;
  let mut step = first_step as u64;
  // `window` holds the bytes from `start` to the end of the file.
  let mut window: Vec<u8> = Vec::new();
  loop {
    let lines = nonblank_window_lines(&window, start > 0);
    if lines.len() >= take || start == 0 {
      let selected = lines[lines.len().saturating_sub(take)..].iter().map(|line| line.to_vec()).collect();
      return Ok((selected, window.len()));
    }
    let len = step.min(start);
    start -= len;
    file.seek(SeekFrom::Start(start)).map_err(io_error)?;
    let mut grown = vec![0; len as usize];
    file.read_exact(&mut grown).map_err(io_error)?;
    grown.extend_from_slice(&window);
    window = grown;
    step = step.saturating_mul(2);
  }
}

/// The lines of `window` that hold a byte other than ASCII whitespace, split on `\n`. With `first_is_partial` set, the
/// first segment is dropped, because the window may begin inside a line.
fn nonblank_window_lines(window: &[u8], first_is_partial: bool) -> Vec<&[u8]> {
  window
    .split(|byte| *byte == b'\n')
    .skip(usize::from(first_is_partial))
    .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
    .collect()
}

fn read_live_range_suffix(path: &Path, start: usize, size: usize) -> std::io::Result<Vec<u8>> {
  let mut file = fs::File::open(path)?;
  file.seek(SeekFrom::Start(start as u64))?;
  let mut bytes = Vec::with_capacity(size.saturating_sub(start));
  file.read_to_end(&mut bytes)?;
  Ok(bytes)
}

/// Split decoded log bytes on universal newlines and parse each segment.
///
/// `\n` and `\r` never occur inside a UTF-8 multibyte sequence, so the byte-boundary split yields the same
/// segments a per-character walk would. The file still must decode strictly, and the error keeps its path.
fn parse_universal_newline_lines(path: &Path, bytes: &[u8]) -> StoreResult<Vec<Option<Arc<ChatEvent>>>> {
  std::str::from_utf8(bytes).map_err(|error| crate::path_error(path, error))?;
  let mut lines = Vec::new();
  let mut start = 0;
  let mut pos = 0;
  while let Some(offset) = memchr2(b'\n', b'\r', &bytes[pos..]) {
    let index = pos + offset;
    let segment = &bytes[start..index];
    // A `\r` immediately before the `\n` folds into one terminator, as `str_methods::universal_newlines` does.
    pos = if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') { index + 2 } else { index + 1 };
    lines.push(ndjson::parse_line_compact(segment).map(Arc::new));
    start = pos;
  }
  if start < bytes.len() {
    lines.push(ndjson::parse_line_compact(&bytes[start..]).map(Arc::new));
  }
  Ok(lines)
}

fn parse_text_lines(path: &Path, lines: Vec<Vec<u8>>) -> StoreResult<Vec<ParsedLiveLine>> {
  lines
    .into_iter()
    .map(|line| {
      let text = String::from_utf8(line).map_err(|error| crate::path_error(path, error))?;
      Ok(ndjson::parse_line_compact(text.as_bytes()).map(Arc::new))
    })
    .collect()
}

fn walk_tail_line_texts(path: &Path, size: usize, count: usize) -> StoreResult<Option<TailLineWalk>> {
  if count == 0 {
    return Ok(Some(TailLineWalk { lines: Vec::new(), byte_start: size, ends_on_boundary: true, bytes_read: 0 }));
  }
  let mut file = match fs::File::open(path) {
    Ok(file) => file,
    Err(error) => {
      tracing::debug!(path = %path.display(), error = %error, "live_range_read_failed");
      return Ok(None);
    }
  };
  let mut parts = Vec::new();
  let mut accumulated = 0usize;
  let mut bound = 0usize;
  let mut pos = size;
  let (spans, ends_on_boundary) = loop {
    if bound >= count + 2 || pos == 0 {
      let bytes = parts.iter().rev().flat_map(|part: &Vec<u8>| part.iter().copied()).collect::<Vec<_>>();
      let (spans, ends_on_boundary) = raw_line_spans(&bytes);
      let complete = spans.len().saturating_sub(usize::from(pos > 0));
      if complete >= count {
        break (spans, ends_on_boundary);
      }
      if pos == 0 {
        return Ok(None);
      }
    }
    if accumulated > LIVE_RANGE_WALK_BYTE_BUDGET {
      return Ok(None);
    }
    let step = TAIL_WINDOW_SIZE.min(pos);
    pos -= step;
    file.seek(SeekFrom::Start(pos as u64)).map_err(|error| crate::path_error(path, error))?;
    let mut chunk = vec![0; step];
    file.read_exact(&mut chunk).map_err(|error| crate::path_error(path, error))?;
    bound += memchr2_iter(b'\n', b'\r', &chunk).count();
    accumulated += step;
    parts.push(chunk);
  };
  let bytes = parts.iter().rev().flat_map(|part| part.iter().copied()).collect::<Vec<_>>();
  if spans.len() < count {
    return Ok(None);
  }
  let first = spans.len() - count;
  let selected = spans[first..].iter().map(|(start, end)| bytes[*start..*end].to_vec()).collect::<Vec<_>>();
  let byte_start = pos + spans[first].0;
  Ok(Some(TailLineWalk { lines: selected, byte_start, ends_on_boundary, bytes_read: accumulated }))
}

fn raw_line_spans(bytes: &[u8]) -> (Vec<(usize, usize)>, bool) {
  let mut spans = Vec::new();
  let mut start = 0;
  let mut pos = 0;
  while let Some(offset) = memchr2(b'\n', b'\r', &bytes[pos..]) {
    let index = pos + offset;
    if bytes[index] == b'\n' {
      // A `\n` terminator: the first of either byte is the newline, so the CR scan could not have ended earlier.
      spans.push((start, index));
      pos = index + 1;
    } else {
      // A `\r` terminator: a following `\n` folds into the same break, as the universal-newline rule does.
      spans.push((start, index));
      pos = if bytes.get(index + 1) == Some(&b'\n') { index + 2 } else { index + 1 };
    }
    start = pos;
  }
  let ends_on_boundary = start == bytes.len();
  if !ends_on_boundary {
    spans.push((start, bytes.len()));
  }
  (spans, ends_on_boundary)
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
