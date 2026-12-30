//! The one whole-log load of a session's live history into the event cache.
//!
//! A load never holds the session's event-cache lock while it reads or parses, so an append never waits for it. It
//! takes the lock twice. The first time it takes a [`LogSnapshot`]: the log's bytes as they stand. The second time it
//! parses the lines appended since then and publishes the cache, so the cache holds every line of the file. A rewrite of
//! the log or a rollback of a failed sync in between starts the load again.
//!
//! One load runs per session at a time, behind the session's load lock. Appends never take that lock. Lock order: the
//! load lock, then the event-cache lock.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use charliebot_core::fsutil::FileBytes;
use charliebot_core::off_worker::off_worker;

use crate::event_cache_ledger::EventCacheLedger;
use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::events_indexed::note_thread_history_bytes;
use crate::lock::lock;
use crate::ndjson::IndexedLines;
use crate::store::CachedChatEvents;
use crate::{Store, StoreError, StoreResult, ndjson, path_error, request_probe};

/// A session's cached history as one hold of its event-cache lock answered it.
pub(crate) struct LoadedHistory {
  pub(crate) generation: u64,
  pub(crate) identity: Arc<()>,
  pub(crate) events: Arc<Vec<SharedChatEvent>>,
  /// Each event's global index, parallel to `events`.
  pub(crate) indices: Arc<Vec<usize>>,
  /// The global index the log's next line takes.
  pub(crate) next_event_index: usize,
}

impl From<&CachedChatEvents> for LoadedHistory {
  fn from(cached: &CachedChatEvents) -> Self {
    Self {
      generation: cached.generation,
      identity: Arc::clone(&cached.identity),
      events: Arc::clone(&cached.events),
      indices: Arc::clone(&cached.indices),
      next_event_index: cached.next_event_index,
    }
  }
}

/// The live log as it stood under one hold of the event-cache lock. No append runs under that hold, so the bytes end
/// where an append left them.
struct LogSnapshot {
  /// The open log, or `None` for a missing or compressed one. The open file keeps its inode from being reused, so the
  /// same inode at the path later means the same file, grown.
  file: Option<File>,
  /// The log's bytes, decompressed for a compressed log, or `None` for a missing or empty one.
  bytes: Option<FileBytes>,
  archive_offset: usize,
  sync_failures: u64,
}

enum Capture {
  Cached(LoadedHistory),
  Cold(LogSnapshot),
}

/// What one load reads and writes, owned, so the load can run on the blocking pool.
struct LoadSlot {
  session_id: String,
  path: PathBuf,
  entry: Arc<Mutex<Option<CachedChatEvents>>>,
  load_lock: Arc<Mutex<()>>,
  ledger: Arc<Mutex<EventCacheLedger>>,
  sync_failures: Arc<AtomicU64>,
  generation: u64,
  #[cfg(any(test, feature = "test-hooks"))]
  read_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

enum Outcome {
  /// The history, and the log bytes this load read, or `None` when another load had published it.
  Loaded(LoadedHistory, Option<u64>),
  /// The log was replaced or rolled back during the read.
  Retry,
  Stopped,
}

fn inode_and_len(path: &Path) -> StoreResult<Option<(u64, u64)>> {
  match fs::metadata(path) {
    Ok(metadata) => Ok(Some((metadata.ino(), metadata.len()))),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(path_error(path, error)),
  }
}

/// The lines of `bytes` as events with their line indices, and the line count; `None` when `should_stop` fired.
fn parse(bytes: &[u8], should_stop: &mut dyn FnMut() -> bool) -> Option<IndexedLines> {
  ndjson::parse_indexed(bytes, &mut || should_stop())
}

impl LoadSlot {
  fn run(
    &self,
    snapshot: LogSnapshot,
    should_stop: &mut dyn FnMut() -> bool,
  ) -> StoreResult<Outcome> {
    let _loading = lock(&self.load_lock, "session load mutex");
    if let Some(cached) = lock(&self.entry, "session event cache mutex").as_ref() {
      return Ok(Outcome::Loaded(cached.into(), None));
    }
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(hook) = &self.read_hook {
      hook();
    }
    request_probe::note(|probe| probe.history_reads += 1);
    if should_stop() {
      return Ok(Outcome::Stopped);
    }
    let prefix: &[u8] = snapshot.bytes.as_deref().unwrap_or(&[]);
    let Some((mut events, mut lines)) = parse(prefix, should_stop) else {
      return Ok(Outcome::Stopped);
    };

    let mut cache = lock(&self.entry, "session event cache mutex");
    if self.sync_failures.load(Ordering::Acquire) != snapshot.sync_failures {
      return Ok(Outcome::Retry);
    }
    let now = inode_and_len(&self.path)?;
    match &snapshot.file {
      Some(file) => {
        let pinned = file.metadata().map_err(|error| path_error(&self.path, error))?.ino();
        if !now.is_some_and(|(inode, len)| inode == pinned && len >= prefix.len() as u64) {
          return Ok(Outcome::Retry);
        }
      }
      // A plain log that appeared beside the compressed one the snapshot read.
      None if now.is_some() && !prefix.is_empty() => return Ok(Outcome::Retry),
      None => {}
    }
    let mut read_bytes = prefix.len() as u64;
    if now.is_some_and(|(_, len)| len > read_bytes) {
      let whole = ndjson::map_log(&self.path)?;
      let mut tail = whole.as_deref().and_then(|bytes| bytes.get(prefix.len()..)).unwrap_or(&[]);
      // An append writes a newline before its line when the log's last line has none. That newline closes a line
      // the prefix counted.
      if !prefix.is_empty() && !prefix.ends_with(b"\n") && !tail.is_empty() {
        let Some(rest) = tail.strip_prefix(b"\n") else { return Ok(Outcome::Retry) };
        tail = rest;
        read_bytes += 1;
      }
      let Some((appended, appended_lines)) = parse(tail, should_stop) else {
        return Ok(Outcome::Stopped);
      };
      events.extend(appended.into_iter().map(|(line, event)| (lines + line, event)));
      lines += appended_lines;
      read_bytes += tail.len() as u64;
    }
    let (events, indices) = split_indexed_events(events, snapshot.archive_offset);
    let cached = CachedChatEvents {
      generation: self.generation,
      identity: Arc::new(()),
      events: Arc::new(events),
      indices: Arc::new(indices),
      next_event_index: snapshot.archive_offset + lines,
    };
    let history = LoadedHistory::from(&cached);
    *cache = Some(cached);
    lock(&self.ledger, "event cache ledger mutex").record(&self.session_id, history.events.len());
    Ok(Outcome::Loaded(history, Some(read_bytes)))
  }
}

/// The `(line, event)` pairs of one live-log read as shared events plus each event's global index.
///
/// The events stay in stored form — no `event_index` stamp — so fact folds can share the cached payloads
/// without carrying the read-time index into facts, checkpoints or forked logs. The parallel `indices` vec
/// carries `index_base + line` for index-space consumers instead.
fn split_indexed_events(
  indexed: Vec<(usize, ChatEvent)>,
  index_base: usize,
) -> (Vec<SharedChatEvent>, Vec<usize>) {
  let mut events = Vec::with_capacity(indexed.len());
  let mut indices = Vec::with_capacity(indexed.len());
  for (line, event) in indexed {
    indices.push(index_base + line);
    events.push(Arc::new(event));
  }
  (events, indices)
}

impl Store {
  /// Run `hook` in every whole-log load, after it took the log's bytes and before it parses them.
  #[cfg(feature = "test-hooks")]
  pub fn set_log_read_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
    *lock(&self.event_read_hook, "event read hook mutex") = Some(hook);
  }

  /// The session's cached history, without a load.
  pub(crate) fn cached_history(&self, session_id: &str) -> Option<LoadedHistory> {
    let entry = self.events_cache_entry(session_id);
    let cache = lock(&entry, "session event cache mutex");
    cache.as_ref().map(LoadedHistory::from)
  }

  fn capture_history(&self, session_id: &str) -> StoreResult<Capture> {
    let entry = self.events_cache_entry(session_id);
    let cache = lock(&entry, "session event cache mutex");
    if let Some(cached) = cache.as_ref() {
      return Ok(Capture::Cached(cached.into()));
    }
    let path = self.chat_events_path(session_id);
    let file = match File::open(&path) {
      Ok(file) => Some(file),
      Err(error) if error.kind() == ErrorKind::NotFound => None,
      Err(error) => return Err(path_error(&path, error)),
    };
    Ok(Capture::Cold(LogSnapshot {
      file,
      bytes: ndjson::map_log(&path)?,
      archive_offset: self.read_archive_offset(session_id)?,
      sync_failures: self.append_syncs.failures(),
    }))
  }

  fn load_slot(&self, session_id: &str) -> LoadSlot {
    let load_lock = Arc::clone(
      lock(&self.load_locks, "load lock map mutex").entry(session_id.to_string()).or_default(),
    );
    LoadSlot {
      session_id: session_id.to_string(),
      path: self.chat_events_path(session_id),
      entry: self.events_cache_entry(session_id),
      load_lock,
      ledger: Arc::clone(&self.event_cache_ledger),
      sync_failures: self.append_syncs.failure_counter(),
      generation: self.next_events_cache_generation(),
      #[cfg(any(test, feature = "test-hooks"))]
      read_hook: lock(&self.event_read_hook, "event read hook mutex").clone(),
    }
  }

  /// Count one load's read and keep the cache within its bound. No cache lock is held, so the bound may evict.
  fn note_load(
    &self,
    session_id: &str,
    path: &Path,
    read_bytes: u64,
    started: Instant,
    caller: &Location<'_>,
  ) {
    self.log_whole_log_load(path, started, caller);
    self.history_work.file_read_bytes.fetch_add(read_bytes, Ordering::Relaxed);
    self.keep_event_cache_within_bound(session_id);
  }

  /// The session's history from the cache, or from a load on the calling thread. `None` when `should_stop` fired.
  #[track_caller]
  pub(crate) fn load_history_until(
    &self,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<LoadedHistory>> {
    // Taken here: `#[track_caller]` does not reach into the closures below.
    let caller = Location::caller();
    #[cfg(test)]
    self.history_reads.fetch_add(1, Ordering::Relaxed);
    loop {
      let snapshot = match self.capture_history(session_id)? {
        Capture::Cached(history) => return Ok(Some(history)),
        Capture::Cold(snapshot) => snapshot,
      };
      let slot = self.load_slot(session_id);
      let started = Instant::now();
      match off_worker(|| slot.run(snapshot, should_stop))? {
        Outcome::Loaded(history, read_bytes) => {
          if let Some(bytes) = read_bytes {
            self.history_work.file_reads.fetch_add(1, Ordering::Relaxed);
            note_thread_history_bytes(bytes);
            self.note_load(session_id, &slot.path, bytes, started, caller);
          }
          return Ok(Some(history));
        }
        Outcome::Retry => {}
        Outcome::Stopped => return Ok(None),
      }
    }
  }

  /// Read a live event file into the shared cache from Tokio's blocking pool.
  #[track_caller]
  pub(crate) fn load_chat_events_shared_async<'a>(
    &'a self,
    session_id: &'a str,
  ) -> impl Future<Output = StoreResult<LoadedHistory>> + Send + 'a {
    // Taken here: `#[track_caller]` does not reach into the future below.
    self.load_history(session_id, Location::caller())
  }

  /// The session's history from the cache, or from a load on Tokio's blocking pool.
  pub(crate) async fn load_history(
    &self,
    session_id: &str,
    caller: &'static Location<'static>,
  ) -> StoreResult<LoadedHistory> {
    loop {
      let snapshot = match self.capture_history(session_id)? {
        Capture::Cached(history) => return Ok(history),
        Capture::Cold(snapshot) => snapshot,
      };
      let slot = self.load_slot(session_id);
      let path = slot.path.clone();
      let started = Instant::now();
      let outcome = tokio::task::spawn_blocking(move || slot.run(snapshot, &mut || false))
        .await
        .map_err(|error| StoreError::new(error.to_string()))??;
      match outcome {
        Outcome::Loaded(history, read_bytes) => {
          if let Some(bytes) = read_bytes {
            self.history_work.file_reads.fetch_add(1, Ordering::Relaxed);
            self.note_load(session_id, &path, bytes, started, caller);
          }
          return Ok(history);
        }
        Outcome::Retry => {}
        Outcome::Stopped => return Err(StoreError::new("a load with no stop request stopped")),
      }
    }
  }
}
