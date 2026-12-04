use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, TryLockError};
use std::time::Instant;

use charliebot_core::{fsutil, str_methods, text_repr};
use memchr::{memchr_iter, memchr2, memchr2_iter};
use serde_json::Value;

use crate::chat_events::{append_event, decode_line, is_chat_events_archive};
use crate::compact::CompactValue;
use crate::event_state::{
  LINE_INDEX_STRIDE, LIVE_RANGE_WALK_BYTE_BUDGET, LineIndex, LiveRangeMemo, ParsedLiveLine, SharedLiveLines,
  TAIL_WINDOW_SIZE, TYPE_HEAD_PROOF_BYTES, TailLineWalk,
};
pub(crate) use crate::event_types::FileIdentity;
pub use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::layout;
use crate::lock::lock;
use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::ndjson;
use crate::read_memos::FileSignature;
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
  /// Append one event, injecting its id and an ISO 8601 timestamp when absent.
  pub async fn append_chat_event(&self, session_id: &str, mut event: Value) -> StoreResult<ChatEvent> {
    let object = event.as_object_mut().ok_or_else(|| StoreError::new("chat event must be a JSON object"))?;
    if !object.contains_key("id") {
      object.insert("id".to_string(), Value::String(uuid::Uuid::new_v4().to_string()));
    }
    if !object.contains_key("timestamp") {
      object.insert("timestamp".to_string(), Value::String(event_timestamp(UtcDateTime::now())));
    }
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let path = self.chat_events_path(session_id);
    #[cfg(any(test, feature = "write-faults"))]
    self.fail_chat_append(session_id, &event, &path)?;
    let before = file_signature(&path)?.map(|(_, signature)| signature);
    let appended = append_event(&path, &event);
    // The count moves after every attempt: an append whose sync fails can still have written its line.
    self.note_history_change();
    let line_bytes = appended?;
    self.record_appended_line_count(&path, before, line_bytes)?;
    let compact = ChatEvent::from_value(&event);
    let mut cached_events = None;
    if let Some(cached) = cache.as_mut() {
      Arc::make_mut(&mut cached.events).push(Arc::new(compact.clone()));
      lock(&self.run_facts_memo, "run facts memo mutex").refresh_events(&cached.identity, Arc::clone(&cached.events));
      cached_events = Some(cached.events.len());
    }
    if let Some(events) = cached_events {
      self.cached_events_changed(session_id, events);
    }
    let kind = compact.get("type").and_then(CompactValue::as_str);
    drop(cache);
    if !self.note_tree_state_event(session_id, kind) {
      self.refresh_tree_index_input(session_id)?;
    }
    // A click on a Waiting on you item moves the row's waiting flag, which the next sidebar poll reads from a fresh
    // probe. Every other append leaves the flag where it is.
    if kind == Some(charliebot_core::event_types::USER)
      && !crate::waiting_clicks::status_waiting_clicks(&compact, session_id).is_empty()
    {
      crate::sidebar_state::mark_sidebar_dirty(session_id);
    }
    Ok(compact)
  }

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
        Err(error) => return Err(StoreError::new(format!("{}: {error}", archive.display()))),
      };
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
    let Some((_, signature)) = file_signature(&path)? else { return Ok((Vec::new(), 0, false)) };
    let key = (path.clone(), limit);
    if let Some((events, total, has_more)) =
      lock(&self.event_read_caches, "event read cache mutex").tail.fresh(&key, signature)
    {
      return Ok((events.as_ref().clone(), total, has_more));
    }
    let total = self.count_chat_event_lines(&path, signature)?;
    let has_more = total > limit;
    if limit == 0 || total == 0 {
      lock(&self.event_read_caches, "event read cache mutex").tail.record(
        key,
        signature,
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
      caches.tail.record(key, signature, (Arc::clone(&events), total, has_more));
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
        lock(&self.event_read_caches, "event read cache mutex").archive_events.record(
          path.to_path_buf(),
          signature,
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
        lock(&self.event_read_caches, "event read cache mutex").archive_events.record(
          path.to_path_buf(),
          signature,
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
            lock(&self.event_read_caches, "event read cache mutex").live_ranges.store(path.clone(), entry.clone());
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
            lock(&self.event_read_caches, "event read cache mutex").live_ranges.store(path.clone(), covered);
            return Ok((result, rel_start));
          }
        }
      }
    }

    if rel_start > 0 {
      let total = self.count_chat_event_lines(&path, signature)?;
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
          lock(&self.event_read_caches, "event read cache mutex").live_ranges.store(path, entry);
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
    lock(&self.event_read_caches, "event read cache mutex").live_ranges.store(path, entry);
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
    let Some((_, signature)) = file_signature(&path)? else { return Ok((Arc::new(Vec::new()), first_line)) };
    let index = self.live_line_index(&path, signature)?;
    let (checkpoint_line, checkpoint_byte) = index.checkpoint_at(first_line);
    let file = match fs::File::open(&path) {
      Ok(file) => file,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        return Ok((Arc::new(Vec::new()), checkpoint_line));
      }
      Err(error) => return Err(StoreError::new(format!("{}: {error}", path.display()))),
    };
    let mut reader = std::io::BufReader::new(file);
    reader
      .seek(SeekFrom::Start(checkpoint_byte))
      .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
    let mut lines = Vec::with_capacity(end.saturating_sub(first_line).min(1024));
    let mut line = Vec::new();
    let mut bytes_read = 0;
    let mut line_index = checkpoint_line;
    while line_index < end {
      line.clear();
      let read = std::io::BufRead::read_until(&mut reader, b'\n', &mut line)
        .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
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
  fn live_line_index(&self, path: &Path, signature: FileSignature) -> StoreResult<LineIndex> {
    self.line_index(path, signature)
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
    let Some((metadata, signature)) = file_signature(&path)? else { return Ok(None) };
    let index = self.line_index(&path, signature)?;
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

  /// Find the first event with `id` in archived and live history.
  pub fn find_event_by_id(&self, session_id: &str, event_id: &str) -> StoreResult<Option<ChatEvent>> {
    Ok(
      self
        .load_all_facts(session_id)?
        .into_iter()
        .find(|event| event.get("id").and_then(CompactValue::as_str) == Some(event_id)),
    )
  }

  /// Return the total event-index extent, using parsed cache length or physical live lines.
  pub fn get_chat_event_count_sync(&self, session_id: &str) -> StoreResult<usize> {
    let offset = self.read_archive_offset(session_id)?;
    if let Some(events) = self.cached_chat_events(session_id) {
      return Ok(offset + events.len());
    }
    let path = self.chat_events_path(session_id);
    let Some((_, signature)) = file_signature(&path)? else { return Ok(offset) };
    Ok(offset + self.count_chat_event_lines(&path, signature)?)
  }

  /// Count physical lines through the 64-entry `(mtime_ns, size)` count memo.
  fn count_chat_event_lines(&self, path: &Path, signature: FileSignature) -> StoreResult<usize> {
    Ok(self.line_index(path, signature)?.count)
  }

  /// The log's line count and checkpoints, through the 64-entry `(mtime_ns, size)` count memo.
  ///
  /// A page's first open of a session counts the session's whole log. The mock home's largest log is 144 MB, and that
  /// read costs 30 ms of the open, single-threaded. A log over [`PARALLEL_COUNT_MIN_BYTES`] is counted in contiguous
  /// ranges at once, one range per core up to [`MAX_COUNT_CORES`]. Ranges can be counted independently because the
  /// count is one sum of newline bytes, and a range boundary never changes it. The scan that counts the newlines also
  /// records where every [`LINE_INDEX_STRIDE`]-th line starts. So a page far inside the log seeks there instead of
  /// reading the head.
  fn line_index(&self, path: &Path, signature: FileSignature) -> StoreResult<LineIndex> {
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
      Err(error) => return Err(StoreError::new(format!("{}: {error}", path.display()))),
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
      caches.count.record(path.to_path_buf(), signature, index.clone());
    }
    Ok(index)
  }

  /// Record the count this append makes. Do so when the count memo holds the count of the file the append grew, and the
  /// append's own line is the whole of the file's growth.
  ///
  /// The page's bootstrap counts a session's log lines to name its event count, and the count memo answers only while
  /// its `(mtime_ns, size)` signature holds. Without this record, every bootstrap that follows an append reads the
  /// whole log again. On the mock home's largest session, that read is the page's whole 15-30 ms. The append writes one
  /// newline-terminated line, separated from an unterminated tail by one newline, so it always adds one physical line.
  /// `line_bytes` is what the append wrote, separator included. Any other growth between the two stats means another
  /// writer moved the file as well, so the memo is left alone.
  fn record_appended_line_count(
    &self,
    path: &Path,
    before: Option<FileSignature>,
    line_bytes: usize,
  ) -> StoreResult<()> {
    let Some(before) = before else { return Ok(()) };
    let Some((held_signature, mut index)) =
      lock(&self.event_read_caches, "event read cache mutex").count.held(&path.to_path_buf())
    else {
      return Ok(());
    };
    if held_signature != before {
      return Ok(());
    }
    let Some((_, after)) = file_signature(path)? else { return Ok(()) };
    if after.size != before.size.saturating_add(line_bytes as u64) {
      return Ok(());
    }
    let separator = u64::from(!ends_with_newline(path, before.size)?);
    // The appended line starts after the separator the append inserted, and it is the next line after the held count.
    index.record_append(before.size + separator);
    lock(&self.event_read_caches, "event read cache mutex").count.record(path.to_path_buf(), after, index);
    Ok(())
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
      tracing::info!(target: "charliebot_store", path = %path.display(), bytes, elapsed_ms = started.elapsed().as_millis() as u64, cached_sessions, cached_events, "chat_events_file_read");
    }
  }

  /// The number of sessions whose live events are cached, and the number of cached events across them.
  ///
  /// An entry that another thread holds is left out: its holder is reading or writing that session. A whole-log load
  /// calls this while it holds its own entry, so this never waits on a lock.
  pub fn events_cache_totals(&self) -> (usize, usize) {
    let entries: Vec<_> = lock(&self.events_cache, "event cache mutex").values().cloned().collect();
    entries.iter().fold((0, 0), |(sessions, events), entry| match entry.try_lock() {
      Ok(cache) => match cache.as_ref() {
        Some(cached) => (sessions + 1, events + cached.events.len()),
        None => (sessions, events),
      },
      Err(TryLockError::WouldBlock) => (sessions, events),
      Err(TryLockError::Poisoned(_)) => panic!("session event cache mutex is not poisoned"),
    })
  }

  pub(crate) fn cached_chat_events(&self, session_id: &str) -> Option<Arc<Vec<SharedChatEvent>>> {
    let cache_entry = lock(&self.events_cache, "event cache mutex").get(session_id).cloned()?;
    let cache = lock(&cache_entry, "session event cache mutex");
    cache.as_ref().map(|cached| Arc::clone(&cached.events))
  }

  /// Archive the oldest consecutive events before `cutoff` and advance metadata `archive_offset`.
  ///
  /// The live log is decoded as strict UTF-8 before any write. Invalid
  /// UTF-8, a non-object line, or a truthy non-string `timestamp` before the split point fails before any write, so
  /// the live log, the archive and `archive_offset` stay unchanged.
  pub async fn archive_events_before(&self, session_id: &str, cutoff: UtcDateTime) -> StoreResult<Option<PathBuf>> {
    let live_path = self.chat_events_path(session_id);
    let raw = match fs::read(&live_path) {
      Ok(raw) => raw,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(StoreError::new(format!("{}: {error}", live_path.display()))),
    };
    let text = std::str::from_utf8(&raw).map_err(|error| {
      StoreError::new(format!("{}: invalid UTF-8 at byte {}", live_path.display(), error.valid_up_to()))
    })?;
    // Universal newlines: `\r\n` and a lone `\r` end a line as `\n` does. `split_terminator` keeps a final line
    // without a terminator and drops the empty tail after a terminated one.
    let normalized = str_methods::universal_newlines(text);
    let mut archived_raw = Vec::new();
    let mut kept_raw = Vec::new();
    let mut split_reached = false;
    let numbered_lines = normalized.split_terminator('\n').enumerate();
    for (index, line) in numbered_lines {
      if split_reached {
        kept_raw.push(line);
        continue;
      }
      if str_methods::strip(line).is_empty() {
        continue;
      }
      if archives_line(line, cutoff, &live_path, index + 1)? {
        archived_raw.push(line);
      } else {
        split_reached = true;
        kept_raw.push(line);
      }
    }
    if archived_raw.is_empty() {
      return Ok(None);
    }
    let date = cutoff.into_inner().date();
    let (iso_year, iso_week, _) = date.to_iso_week_date();
    let archive_dir = live_path.parent().expect("event log path has a parent").join(layout::ARCHIVES_DIR_NAME);
    fs::create_dir_all(&archive_dir).map_err(|error| StoreError::new(format!("{}: {error}", archive_dir.display())))?;
    let archive_path = archive_dir.join(format!("chat_events.{iso_year}-W{iso_week:02}.jsonl"));
    let mut archive = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&archive_path)
      .map_err(|error| StoreError::new(format!("{}: {error}", archive_path.display())))?;
    for line in &archived_raw {
      archive
        .write_all(line.as_bytes())
        .and_then(|()| archive.write_all(b"\n"))
        .map_err(|error| StoreError::new(format!("{}: {error}", archive_path.display())))?;
    }
    drop(archive);
    let mut replacement = String::new();
    for line in kept_raw {
      replacement.push_str(line);
      replacement.push('\n');
    }
    let rewritten = fsutil::atomic_write_text(&live_path, &replacement)
      .map_err(|error| StoreError::new(format!("{}: {error}", live_path.display())));
    // The count moves after every attempt: a rewrite whose later step fails can still have replaced the log.
    self.note_history_change();
    rewritten?;
    let archived_count = archived_raw.len() as i64;
    self
      .mutate_fresh(session_id, false, true, |meta: &mut SessionMetadata| {
        meta.archive_offset += archived_count;
        Ok(true)
      })
      .await?;
    self.clear_chat_events_cache(session_id);
    Ok(Some(archive_path))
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
    let metadata = match fs::metadata(&dir) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
      Err(error) => return Err(StoreError::new(format!("{}: {error}", dir.display()))),
    };
    let signature = FileSignature::from_metadata(&metadata);
    if let Some(paths) = lock(&self.event_read_caches, "event read cache mutex").archive_paths.fresh(&dir, signature) {
      return Ok(paths);
    }
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
      Err(error) => return Err(StoreError::new(format!("{}: {error}", dir.display()))),
    };
    let mut paths = Vec::new();
    for entry in entries {
      let entry = entry.map_err(|error| StoreError::new(format!("{}: {error}", dir.display())))?;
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
    lock(&self.event_read_caches, "event read cache mutex").archive_paths.record(dir, signature, Arc::clone(&paths));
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

/// Whether the byte before `size` in `path` ends a line, or the file holds nothing yet.
///
/// The count charges one for a final line without a newline. A reader uses this to tell whether a byte range that
/// starts at `size` starts on a line boundary.
pub(crate) fn ends_with_newline(path: &Path, size: u64) -> StoreResult<bool> {
  if size == 0 {
    return Ok(true);
  }
  let mut file = fs::File::open(path).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  file.seek(SeekFrom::Start(size - 1)).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  let mut last = [0u8; 1];
  file.read_exact(&mut last).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  Ok(last[0] == b'\n')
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
    let scan = scan.map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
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
    let read = file
      .read_at(&mut chunk[..want], offset)
      .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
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
  let read =
    file.read_at(&mut byte, len - 1).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  Ok((read == 1).then_some(byte[0]))
}

fn file_signature(path: &Path) -> StoreResult<Option<(fs::Metadata, FileSignature)>> {
  match fs::metadata(path) {
    Ok(metadata) => Ok(Some((metadata.clone(), FileSignature::from_metadata(&metadata)))),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(StoreError::new(format!("{}: {error}", path.display()))),
  }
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

fn open_fact_file(path: &Path) -> StoreResult<Option<fsutil::FileBytes>> {
  match fsutil::read_or_map_file(path) {
    Ok(map) => Ok(map),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(StoreError::new(format!("{}: {error}", path.display()))),
  }
}

struct ReverseFactLines<'a> {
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
  fn new(bytes: &'a [u8], floor: u64, end: u64) -> Self {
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

  fn next_line(&mut self) -> Option<&'a [u8]> {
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
fn type_head_verdict(head: &[u8], types: &[&str]) -> Option<bool> {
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
  let mut file = fs::File::open(path).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  file
    .seek(SeekFrom::Start(file_size - TAIL_WINDOW_SIZE as u64))
    .map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  let mut window = Vec::with_capacity(TAIL_WINDOW_SIZE);
  file.read_to_end(&mut window).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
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
  let io_error = |error: std::io::Error| StoreError::new(format!("{}: {error}", path.display()));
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
  std::str::from_utf8(bytes).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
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
      let text = String::from_utf8(line).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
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
    file.seek(SeekFrom::Start(pos as u64)).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
    let mut chunk = vec![0; step];
    file.read_exact(&mut chunk).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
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

fn event_timestamp(value: UtcDateTime) -> String {
  let datetime = value.into_inner();
  let base = format!(
    "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
    datetime.year(),
    u8::from(datetime.month()),
    datetime.day(),
    datetime.hour(),
    datetime.minute(),
    datetime.second(),
  );
  if datetime.microsecond() == 0 {
    format!("{base}+00:00")
  } else {
    format!("{base}.{:06}+00:00", datetime.microsecond())
  }
}

/// Whether a non-blank line before the split point is an event older than `cutoff`. A line that is not JSON, or
/// whose `timestamp` is missing, falsy or unparsable, is not archived and starts the kept part. A JSON value that
/// is not an object, or a truthy `timestamp` that is not a string, fails the archive.
fn archives_line(line: &str, cutoff: UtcDateTime, live_path: &Path, line_number: usize) -> StoreResult<bool> {
  let Ok(event) = decode_line(str_methods::strip(line).as_bytes()) else {
    tracing::debug!(path = %live_path.display(), line = line_number, "chat_event_archive_parse_skip");
    return Ok(false);
  };
  let Value::Object(event) = event else {
    return Err(StoreError::new(format!("{}:{line_number}: chat event is not a JSON object", live_path.display())));
  };
  let timestamp = match event.get("timestamp") {
    Some(timestamp) if text_repr::is_truthy(timestamp) => timestamp,
    _ => return Ok(false),
  };
  let Value::String(timestamp) = timestamp else {
    return Err(StoreError::new(format!(
      "{}:{line_number}: chat event timestamp is not a string",
      live_path.display()
    )));
  };
  let Ok(parsed) = UtcDateTime::parse(timestamp) else {
    tracing::debug!(path = %live_path.display(), line = line_number, "chat_event_archive_ts_parse_skip");
    return Ok(false);
  };
  Ok(parsed < cutoff)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::store::test_support::make_test_store;
  use serde_json::json;
  use std::sync::{Mutex, mpsc};
  use std::time::Duration;

  /// A missing metadata.json has no archive, so its offset is 0. One that exists but cannot be parsed fails the read: a
  /// fold without its archive would answer a different history.
  #[test]
  fn an_unparseable_metadata_file_fails_the_archive_offset_read_and_a_missing_one_has_offset_zero() {
    let (_home, store) = make_test_store();
    assert_eq!(store.read_archive_offset("synthetic").unwrap(), 0, "a missing metadata.json has no archive");

    let path = store.metadata_path("synthetic");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"archive_offset\": 3, ").unwrap();
    store.read_archive_offset("synthetic").unwrap_err();
  }

  #[test]
  fn event_timestamp_matches_isoformat_offset() {
    let value = UtcDateTime::parse("2026-01-01T00:00:00.123400Z").unwrap();
    assert_eq!(event_timestamp(value), "2026-01-01T00:00:00.123400+00:00");
  }

  #[test]
  fn archive_path_uses_the_cutoff_iso_week() {
    let value = UtcDateTime::parse("2021-01-01T12:00:00Z").unwrap();
    let (year, week, _) = value.into_inner().date().to_iso_week_date();
    assert_eq!((year, week), (2020, 53));
  }

  #[test]
  fn raw_line_spans_split_on_newlines_and_lone_carriage_returns() {
    assert_eq!(raw_line_spans(b"a\nb\rc\r\nd"), (vec![(0, 1), (2, 3), (4, 5), (7, 8)], false));
    assert_eq!(raw_line_spans(b"a\nb\n"), (vec![(0, 1), (2, 3)], true));
    assert_eq!(raw_line_spans(b"a\r\nb\r"), (vec![(0, 1), (3, 4)], true), "a trailing CR is a boundary");
    assert_eq!(raw_line_spans(b"a\r\nb\rc"), (vec![(0, 1), (3, 4), (5, 6)], false));
    assert_eq!(raw_line_spans(b""), (Vec::<(usize, usize)>::new(), true));
  }

  #[test]
  fn universal_newline_lines_fold_crlf_and_a_lone_cr() {
    let path = Path::new("synthetic-events.jsonl");
    let contents = |bytes: &[u8]| -> Vec<String> {
      parse_universal_newline_lines(path, bytes)
        .unwrap()
        .into_iter()
        .map(|event| {
          event
            .map(|event| event.to_value()["content"].as_str().expect("every segment parses an object").to_string())
            .unwrap_or_default()
        })
        .collect()
    };
    assert_eq!(contents(b"{\"content\":\"a\"}\r\n{\"content\":\"b\"}\n{\"content\":\"c\"}"), ["a", "b", "c"]);
    assert_eq!(contents(b"{\"content\":\"a\"}\r{\"content\":\"b\"}"), ["a", "b"], "a lone CR terminates a line");
    assert_eq!(contents(b"\n\n{\"content\":\"x\"}\n"), ["", "", "x"], "blank lines stay as skipped slots");
    assert_eq!(contents(b"{\"content\":\"a\"}\n"), ["a"], "a trailing terminator opens no extra line");
  }

  #[test]
  fn universal_newline_lines_reject_invalid_utf8() {
    let path = Path::new("synthetic-events.jsonl");
    assert!(parse_universal_newline_lines(path, b"{\"content\": \"\xff\"}").is_err());
  }

  #[test]
  fn reverse_fact_walk_counts_only_the_mapped_span_through_the_newest_fact() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("chat_events.jsonl");
    let mut raw = String::new();
    for index in 0..2000 {
      raw.push_str(&format!("{{\"type\":\"user\",\"content\":\"synthetic padding {index}\"}}\n"));
    }
    let fact_start = raw.len();
    raw.push_str("{\"type\":\"task_closed\",\"outcome\":\"completed\"}\n");
    std::fs::write(&path, &raw).unwrap();
    let mut visits = 0;

    let (state, mapped_bytes) =
      visit_file_facts_from_end_with_span(&path, raw.len() as u64, &["task_closed"], &mut |event| {
        visits += 1;
        event.get("outcome").and_then(CompactValue::as_str).map(str::to_string)
      })
      .unwrap();

    assert_eq!(state.as_deref(), Some("completed"));
    assert_eq!(visits, 1, "the newest lifecycle fact ends the walk");
    assert_eq!(mapped_bytes, mapped_span(raw.len(), fact_start - 1, raw.len()));
    assert!(mapped_bytes <= fsutil::page_bytes() as usize);
    assert!(mapped_bytes * 20 < raw.len(), "older padding stays outside the mapped span");
  }

  #[test]
  fn reverse_fact_walk_counts_pages_crossed_by_a_long_trailing_line() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("chat_events.jsonl");
    let page_bytes = fsutil::page_bytes() as usize;
    let mut raw = String::new();
    for index in 0..2000 {
      raw.push_str(&format!("{{\"type\":\"user\",\"content\":\"synthetic padding {index}\"}}\n"));
    }
    let fact_start = raw.len();
    raw.push_str("{\"type\":\"task_closed\",\"outcome\":\"cancelled\"}\n");
    raw.push_str(&format!("{{\"type\":\"user\",\"content\":\"{}\"}}\n", "x".repeat(3 * page_bytes)));
    std::fs::write(&path, &raw).unwrap();
    let mut visits = 0;

    let (state, mapped_bytes) =
      visit_file_facts_from_end_with_span(&path, raw.len() as u64, &["task_closed"], &mut |event| {
        visits += 1;
        event.get("outcome").and_then(CompactValue::as_str).map(str::to_string)
      })
      .unwrap();

    assert_eq!(state.as_deref(), Some("cancelled"));
    assert_eq!(visits, 1, "the walk stops after finding the older lifecycle fact");
    assert_eq!(mapped_bytes, mapped_span(raw.len(), fact_start - 1, raw.len()));
    assert!(mapped_bytes > 3 * page_bytes, "the entire long line's pages are touched");
    assert!(mapped_bytes * 4 < raw.len(), "older padding stays outside the mapped span");
  }

  #[tokio::test]
  async fn event_count_tail_and_global_range_reads_agree() {
    let (_home, store) = make_test_store();
    let mut expected = Vec::new();
    for index in 0..5 {
      expected.push(store.append_chat_event("synthetic", json!({"type": "user", "content": index})).await.unwrap());
    }

    assert_eq!(store.get_chat_event_count_sync("synthetic").unwrap(), expected.len());
    let (tail, total, has_more) = store.load_chat_events_tail("synthetic", 2).unwrap();
    assert_eq!(tail, expected[3..]);
    assert_eq!(total, 5);
    assert!(has_more);

    let (range, has_earlier) = store.load_chat_events_range("synthetic", 1, 4).unwrap();
    assert_eq!(range, expected[1..4]);
    assert!(has_earlier);
    let (full, has_earlier) = store.load_chat_events_range("synthetic", 0, 5).unwrap();
    assert_eq!(full, expected);
    assert!(!has_earlier);
  }

  #[tokio::test]
  async fn event_cache_generation_keeps_identity_on_append_and_changes_after_clear() {
    let (_home, store) = make_test_store();
    let path = store.chat_events_path("synthetic");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{\"id\":\"event-a\",\"type\":\"user\"}\n").unwrap();
    let (initial_generation, initial_identity, initial_events) =
      store.live_events_with_generation("synthetic").unwrap();
    assert_eq!(initial_events.len(), 1);

    store.append_chat_event("synthetic", json!({"id": "event-b", "type": "user"})).await.unwrap();
    let (append_generation, append_identity, appended_events) = store.live_events_with_generation("synthetic").unwrap();
    assert_eq!(append_generation, initial_generation, "append preserves the Python event-list identity");
    assert!(Arc::ptr_eq(&append_identity, &initial_identity), "append preserves the event-list memo key");
    assert_eq!(appended_events.len(), 2);

    store.clear_chat_events_cache("synthetic");
    let (replacement_generation, replacement_identity, replacement_events) =
      store.live_events_with_generation("synthetic").unwrap();
    assert_ne!(replacement_generation, append_generation, "cache replacement gives the Python-style new list identity");
    assert!(!Arc::ptr_eq(&replacement_identity, &append_identity), "replacement changes the event-list memo key");
    assert_eq!(replacement_events.len(), 2);
  }

  #[tokio::test]
  async fn an_appended_status_click_marks_its_row_for_a_fresh_sidebar_probe() {
    let (_home, store) = make_test_store();
    store.append_chat_event("synthetic", json!({"type": "user", "content": "an ordinary message"})).await.unwrap();
    assert!(!crate::sidebar_state::is_dirty("synthetic"), "an ordinary message leaves the row where it is");
    store
      .append_chat_event(
        "synthetic",
        json!({"type": "user", "content": "[Status · Waiting on you]\n1. ▸ Waiting on you · session synthetic · list 0123456789abcdef · since 2026-11-06T16:50:57Z · #1\n   ↳ Done"}),
      )
      .await
      .unwrap();
    assert!(crate::sidebar_state::is_dirty("synthetic"), "a click moves the row's waiting flag");
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn cold_read_of_one_session_does_not_block_another_sessions_append() {
    let (_home, store) = make_test_store();
    let store = Arc::new(store);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
      entered_tx.send(()).unwrap();
      release_rx.lock().unwrap().recv().unwrap();
    }));

    let reader_store = Arc::clone(&store);
    let reader = tokio::task::spawn_blocking(move || reader_store.load_chat_events_shared_sync("synthetic-a"));
    let entered = entered_rx.recv_timeout(Duration::from_secs(1)).is_ok();
    if !entered {
      let _ = release_tx.send(());
      reader.await.unwrap().unwrap();
      panic!("cold read did not reach its file-read hook");
    }

    let append_store = Arc::clone(&store);
    let mut append = tokio::spawn(async move {
      append_store.append_chat_event("synthetic-b", json!({"id": "event-b", "type": "user"})).await
    });
    let append_result = tokio::time::timeout(Duration::from_secs(1), &mut append).await;
    let appended_while_read_held = append_result.is_ok();
    release_tx.send(()).unwrap();
    reader.await.unwrap().unwrap();
    let appended = match append_result {
      Ok(result) => result.unwrap().unwrap(),
      Err(_) => append.await.unwrap().unwrap(),
    };

    assert!(appended_while_read_held, "session B append waited for session A file read");
    assert_eq!(appended["id"].as_str(), Some("event-b"));
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
  async fn cold_events_fill_on_a_thread_keeps_an_append_exactly_once() {
    for append_first in [true, false] {
      let (_home, store) = make_test_store();
      let store = Arc::new(store);
      let session_id = "synthetic-cold-fill";
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{\"id\": \"seed\", \"type\": \"user\"}\n").unwrap();
      let event = json!({"id": "appended", "type": "user"});
      if append_first {
        store.append_chat_event(session_id, event).await.unwrap();
      } else {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
          entered_tx.send(()).unwrap();
          release_rx.lock().unwrap().recv().unwrap();
        }));
        let reader_store = Arc::clone(&store);
        let reader =
          tokio::task::spawn_blocking(move || reader_store.load_chat_events_shared_sync(session_id).map(|_| ()));
        assert!(entered_rx.recv_timeout(Duration::from_secs(1)).is_ok(), "the cold fill reaches its file read");
        let append_store = Arc::clone(&store);
        let append = tokio::spawn(async move { append_store.append_chat_event(session_id, event).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        release_tx.send(()).unwrap();
        reader.await.unwrap().unwrap();
        append.await.unwrap().unwrap();
        *store.event_read_hook.lock().unwrap() = None;
      }

      let file_ids: Vec<String> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
        .collect();
      let cached = store.load_chat_events_shared_sync(session_id).unwrap();
      let cached_ids: Vec<String> =
        cached.iter().map(|event| event.get("id").and_then(CompactValue::as_str).unwrap().to_string()).collect();
      assert_eq!(cached_ids, file_ids, "append_first={append_first}");
      assert_eq!(store.events_cache_totals(), (1, 2), "append_first={append_first}");
    }
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn one_forced_concurrent_append_during_a_cold_read_lands_once_in_cache_and_file() {
    let (_home, store) = make_test_store();
    let store = Arc::new(store);
    let session_id = "synthetic-same-session";
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"").unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    *store.event_read_hook.lock().unwrap() = Some(Arc::new(move || {
      entered_tx.send(()).unwrap();
      release_rx.lock().unwrap().recv().unwrap();
    }));

    let reader_store = Arc::clone(&store);
    let reader = tokio::task::spawn_blocking(move || reader_store.load_chat_events_shared_sync(session_id));
    let entered = entered_rx.recv_timeout(Duration::from_secs(1)).is_ok();
    if !entered {
      let _ = release_tx.send(());
      reader.await.unwrap().unwrap();
      panic!("cold read did not reach its file-read hook");
    }

    let (started_tx, started_rx) = mpsc::channel();
    let append_store = Arc::clone(&store);
    let append = tokio::spawn(async move {
      started_tx.send(()).unwrap();
      append_store.append_chat_event(session_id, json!({"id": "appended", "type": "user"})).await
    });
    started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    release_tx.send(()).unwrap();
    reader.await.unwrap().unwrap();
    append.await.unwrap().unwrap();

    let cached = store.load_chat_events_shared_sync(session_id).unwrap();
    let file_events = ndjson::read_file_compact(&path).unwrap();
    assert_eq!(cached.len(), 1, "one append lands once in the cache");
    assert_eq!(file_events.len(), 1, "one append lands once in the file");
    assert_eq!(cached[0]["id"].as_str(), Some("appended"));
    assert_eq!(file_events[0]["id"].as_str(), Some("appended"));
    assert_eq!(cached[0]["id"].to_value(), file_events[0]["id"].to_value(), "cache and file order agree");
  }

  #[tokio::test]
  async fn shared_reads_reuse_the_snapshot_until_append() {
    let (_home, store) = make_test_store();
    store.append_chat_event("synthetic-shared", json!({"id": "first", "type": "user"})).await.unwrap();

    let first = store.load_chat_events_shared_sync("synthetic-shared").unwrap();
    let second = store.load_chat_events_shared_sync("synthetic-shared").unwrap();
    assert!(Arc::ptr_eq(&first, &second));

    store.append_chat_event("synthetic-shared", json!({"id": "second", "type": "user"})).await.unwrap();
    let appended = store.load_chat_events_shared_sync("synthetic-shared").unwrap();
    assert!(!Arc::ptr_eq(&first, &appended));
    assert_eq!(first.len(), 1);
    assert_eq!(appended.last().unwrap()["id"].as_str(), Some("second"));
  }

  #[tokio::test]
  async fn cancelled_archive_read_checks_lines_and_does_not_memoize_a_prefix() {
    let (_home, store) = make_test_store();
    let session_id = "synthetic-cancelled-archive";
    let archive_path =
      store.chat_events_path(session_id).parent().unwrap().join("archives").join("chat_events.2026-W01.jsonl");
    fs::create_dir_all(archive_path.parent().unwrap()).unwrap();
    fs::write(&archive_path, b"{\"id\":\"first\"}\n{\"id\":\"second\"}\n{\"id\":\"third\"}\n").unwrap();

    let mut checks = 0;
    let interrupted = store
      .load_archive_range_until(session_id, 0, 3, &mut || {
        checks += 1;
        checks == 6
      })
      .unwrap();
    assert!(interrupted.is_none(), "the archive range stops before returning a parsed prefix");
    assert_eq!(checks, 6, "the archive reader checks cancellation between physical event lines");
    assert_eq!(
      store.event_read_caches.lock().unwrap().archive_file_reads,
      1,
      "the interrupted file was opened once and its partial events were not cached"
    );

    let complete = store.load_archive_range(session_id, 0, 3).unwrap();
    assert_eq!(
      complete.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>(),
      ["first", "second", "third"]
    );
    assert_eq!(store.event_read_caches.lock().unwrap().archive_file_reads, 2, "the uncached file was read again");
  }

  #[tokio::test]
  async fn event_deltas_share_the_cached_vector_and_expose_the_suffix_index() {
    let (_home, store) = make_test_store();
    store.append_chat_event("synthetic-delta", json!({"id": "first", "type": "user"})).await.unwrap();
    store.append_chat_event("synthetic-delta", json!({"id": "second", "type": "user"})).await.unwrap();
    let events = store.load_chat_events_shared_sync("synthetic-delta").unwrap();

    let first = store.load_chat_events_delta_sync("synthetic-delta", None, 0).unwrap();
    assert!(Arc::ptr_eq(&events, &first.events));
    assert_eq!(first.start_index, 0);
    let suffix = store.load_chat_events_delta_sync("synthetic-delta", Some(first.generation), 1).unwrap();
    assert!(Arc::ptr_eq(&events, &suffix.events));
    assert_eq!(suffix.start_index, 1);
    assert_eq!(suffix.events[suffix.start_index]["id"].as_str(), Some("second"));
  }

  /// The `\n`-separated segments of `bytes`, as `slice::split` yields them. memchr finds the newlines, because a
  /// per-byte `split` is slow in the unoptimized test build.
  fn newline_segments(bytes: &[u8]) -> Vec<&[u8]> {
    let mut segments = Vec::new();
    let mut start = 0;
    for index in memchr_iter(b'\n', bytes) {
      segments.push(&bytes[start..index]);
      start = index + 1;
    }
    segments.push(&bytes[start..]);
    segments
  }

  /// Reference implementation used to check that returned tail lines keep their existing content.
  fn read_ndjson_tail_lines_before(path: &Path, file_size: u64, take: usize) -> StoreResult<(Vec<Vec<u8>>, usize)> {
    let mut file = fs::File::open(path).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
    let mut tail_bytes_read = 0;
    if file_size > TAIL_WINDOW_SIZE as u64 {
      let start = file_size - TAIL_WINDOW_SIZE as u64;
      file.seek(SeekFrom::Start(start)).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
      let mut window = Vec::with_capacity(TAIL_WINDOW_SIZE);
      file.read_to_end(&mut window).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
      tail_bytes_read = window.len();
      let mut lines: Vec<&[u8]> = newline_segments(&window).into_iter().skip(1).collect();
      if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
      }
      let nonblank: Vec<&[u8]> = lines.into_iter().filter(|line| !line.iter().all(u8::is_ascii_whitespace)).collect();
      if nonblank.len() >= take {
        return Ok((nonblank[nonblank.len() - take..].iter().map(|line| line.to_vec()).collect(), window.len()));
      }
    }
    file.seek(SeekFrom::Start(0)).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
    let mut lines = newline_segments(&bytes);
    if bytes.ends_with(b"\n") {
      lines.pop();
    }
    let nonblank: Vec<&[u8]> = lines.into_iter().filter(|line| !line.iter().all(u8::is_ascii_whitespace)).collect();
    let start = nonblank.len().saturating_sub(take);
    Ok((nonblank[start..].iter().map(|line| line.to_vec()).collect(), tail_bytes_read + bytes.len()))
  }

  fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
  }

  #[test]
  fn tail_lines_equal_the_previous_read_on_edge_cases_at_every_take_and_step() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let long = "x".repeat(3_000);
    let cases: Vec<Vec<u8>> = vec![
      b"".to_vec(),
      b"{\"id\":1}".to_vec(),
      b"{\"id\":1}\n".to_vec(),
      b"\n\n".to_vec(),
      b"  \n\t\n\r\n".to_vec(),
      b"a\n\n  \r\n\t\nb\n".to_vec(),
      b"a\r\nb\r\nc\r\n".to_vec(),
      b"a\rb\nc\rd".to_vec(),
      format!("{long}\n{long}\nlast\n").into_bytes(),
      format!("first\n{long}\n  \n").into_bytes(),
      format!("first\n{long}").into_bytes(),
    ];
    for case in &cases {
      fs::write(&path, case).unwrap();
      let segments = case.split(|byte| *byte == b'\n').count();
      for take in 0..=segments + 1 {
        let expected = read_ndjson_tail_lines_before(&path, case.len() as u64, take).unwrap().0;
        for step in [1, 2, 3, 5, 16, 64, TAIL_WINDOW_SIZE] {
          let actual = read_ndjson_tail_lines_from_step(&path, take, step).unwrap().0;
          assert_eq!(actual, expected, "take {take}, first step {step}, log {:?}", String::from_utf8_lossy(case));
        }
      }
    }
  }

  #[test]
  fn tail_lines_equal_the_previous_read_on_random_logs() {
    const ALPHABET: &[u8] = b"ax \t\r\n\n\n";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    // Each take and first step opens the log once, so eight seeded logs keep this unit test well under its bound.
    for _ in 0..8 {
      let target = xorshift(&mut state) as usize % 240;
      let mut log = Vec::new();
      while log.len() < target {
        if xorshift(&mut state).is_multiple_of(25) {
          log.extend(std::iter::repeat_n(b'x', xorshift(&mut state) as usize % 120));
        } else {
          log.push(ALPHABET[xorshift(&mut state) as usize % ALPHABET.len()]);
        }
      }
      fs::write(&path, &log).unwrap();
      let segments = log.split(|byte| *byte == b'\n').count();
      for take in 0..=segments + 1 {
        let expected = read_ndjson_tail_lines_before(&path, log.len() as u64, take).unwrap().0;
        for step in [1, 2, 3, 7, 16, 64, 200, TAIL_WINDOW_SIZE] {
          let actual = read_ndjson_tail_lines_from_step(&path, take, step).unwrap().0;
          assert_eq!(actual, expected, "take {take}, first step {step}, log {:?}", String::from_utf8_lossy(&log));
        }
      }
    }
  }

  #[test]
  fn tail_lines_equal_the_previous_read_past_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    // One line longer than the read window starts before the window, so the first window holds only the tail lines.
    // Each take past them steps back across that line, and the takes of 41 and up read past the window.
    let mut log = String::new();
    for index in 0..5_000 {
      log.push_str(&format!("{{\"id\":{index}}}\n"));
    }
    log.push_str(&format!("{}\n", "L".repeat(TAIL_WINDOW_SIZE + 1)));
    for index in 0..40 {
      log.push_str(&format!("{{\"id\":\"tail-{index}\"}}\n\n"));
    }
    assert!(log.len() > TAIL_WINDOW_SIZE, "the fixture must be larger than the read window");
    fs::write(&path, &log).unwrap();
    for take in [1, 2, 7, 40, 41, 5_000, 13_000] {
      let expected = read_ndjson_tail_lines_before(&path, log.len() as u64, take).unwrap().0;
      assert_eq!(read_ndjson_tail_lines(&path, take).unwrap().0, expected, "take {take}");
    }
  }

  #[test]
  fn tail_read_stops_at_one_window_for_short_lines_and_at_the_lines_it_needs_for_long_ones() {
    let dir = tempfile::tempdir().unwrap();
    let short_path = dir.path().join("short.jsonl");
    let short_line = format!("{{\"id\":\"{}\"}}\n", "s".repeat(40));
    fs::write(&short_path, short_line.repeat(40_000)).unwrap();
    let (lines, bytes_read) = read_ndjson_tail_lines(&short_path, 10).unwrap();
    assert_eq!(lines.len(), 10);
    assert_eq!(bytes_read, TAIL_WINDOW_SIZE);

    let big = "b".repeat(300 * 1024);
    let long_path = dir.path().join("long.jsonl");
    let mut log = short_line.repeat(40_000);
    for _ in 0..3 {
      log.push_str(&big);
      log.push('\n');
    }
    fs::write(&long_path, &log).unwrap();
    let (lines, bytes_read) = read_ndjson_tail_lines(&long_path, 2).unwrap();
    assert_eq!(lines, vec![big.as_bytes().to_vec(), big.as_bytes().to_vec()]);
    // The two returned lines span `span` bytes to the end of the log. The steps double, so the read stays under twice
    // the span plus one window, and well short of the whole log.
    let span = 2 * (big.len() as u64 + 1);
    assert!(bytes_read as u64 <= 2 * (span + TAIL_WINDOW_SIZE as u64), "read {bytes_read} bytes");
    assert!((bytes_read as u64) < log.len() as u64, "the read stays short of the whole {} B log", log.len());
  }

  mod parity {
    use super::*;
    use crate::{StoreHooks, StoreResult};
    use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;

    struct Labels;
    impl crate::AccountLabelKeeper for Labels {
      fn record_account_label(&self, meta: &mut SessionMetadata, label: Option<&str>) -> StoreResult<bool> {
        let value = label.map_or(Value::Null, |label| Value::String(label.to_string()));
        if meta.extra("claude_account") == Some(&value) {
          return Ok(false);
        }
        meta.set_extra("claude_account", value);
        Ok(true)
      }

      fn account_label(&self, meta: &SessionMetadata) -> Option<String> {
        meta.extra("claude_account").and_then(Value::as_str).map(str::to_string)
      }
    }

    struct Anchors;
    impl crate::AnchorFieldReconciler for Anchors {
      fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()> {
        attempted.cc_session_id.clone_from(&disk.cc_session_id);
        attempted.native_backend.clone_from(&disk.native_backend);
        Ok(())
      }
    }

    struct Listing;
    impl crate::SequenceListingFields for Listing {
      fn owns_session(&self, _meta: &SessionMetadata) -> bool {
        false
      }
      fn listing_fields(
        &self,
        _: &[String],
        _: UtcDateTime,
      ) -> StoreResult<HashMap<String, serde_json::Map<String, Value>>> {
        Ok(HashMap::new())
      }
      fn sequence_subtree_roots(&self, _: &[Arc<SessionMetadata>]) -> StoreResult<HashMap<String, String>> {
        Ok(HashMap::new())
      }
      fn view_subtree_roots(
        &self,
        _: &[Arc<SessionMetadata>],
      ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
        Ok(HashMap::new())
      }
    }

    fn test_store(home: &std::path::Path) -> Store {
      let cfg = charliebot_core::config::load_config(home, &charliebot_core::config::ConfigSchema::default()).unwrap();
      Store::new(
        cfg,
        vec![MetadataSlot {
          owner: "probe",
          on: MetadataFile::Session,
          after: Some("group"),
          fields: vec![SlotField { name: "probe_note", default: Value::Null }],
        }],
        StoreHooks {
          account_labels: Some(Arc::new(Labels)),
          anchor_reconciler: Some(Arc::new(Anchors)),
          sequence_listing: Some(Arc::new(Listing)),
          runtime_events: Some(Arc::new(crate::hooks::EmptyRuntimeEventHooks)),
          sequence_archive: Some(Arc::new(crate::store::test_support::SequenceArchive)),
          sequence_binding_mover: Some(Arc::new(crate::store::test_support::BindingMover)),
        },
      )
      .unwrap()
    }

    fn seed_metadata(store: &Store, session_id: &str) {
      let meta = SessionMetadata::new(session_id, "seed", crate::metadata::TaskProfile::Manager);
      let path = store.metadata_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, meta.to_json_string(&store.slots, true)).unwrap();
    }

    fn ids(events: &[ChatEvent]) -> Vec<String> {
      events.iter().map(|event| event["id"].as_str().unwrap().to_string()).collect()
    }

    fn shared_ids(events: &[SharedChatEvent]) -> Vec<String> {
      events.iter().map(|event| event["id"].as_str().unwrap().to_string()).collect()
    }

    /// The old head lands in a weekly archive file, the live file keeps the retained tail, the
    /// offset advances, and the next append continues the global numbering.
    #[tokio::test]
    async fn archiving_the_old_head_advances_the_offset_and_continues_global_indexes() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let mut body = String::new();
      for index in 0..6 {
        body.push_str(&format!("{{\"id\": \"old-{index}\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}}\n"));
      }
      for index in 0..3 {
        body.push_str(&format!("{{\"id\": \"new-{index}\", \"timestamp\": \"2025-02-05T00:00:0{}+00:00\"}}\n", index));
      }
      std::fs::write(&path, body).unwrap();

      let archive = store
        .archive_events_before(session_id, UtcDateTime::parse("2025-02-04T00:00:00Z").unwrap())
        .await
        .unwrap()
        .unwrap();
      assert!(archive.ends_with("chat_events.2025-W06.jsonl"), "{}", archive.display());
      let archive_text = std::fs::read_to_string(&archive).unwrap();
      let archive_ids: Vec<String> = archive_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
        .collect();
      assert_eq!(archive_ids, (0..6).map(|index| format!("old-{index}")).collect::<Vec<_>>());
      let live_text = std::fs::read_to_string(&path).unwrap();
      let live_ids: Vec<String> = live_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["id"].as_str().unwrap().to_string())
        .collect();
      assert_eq!(live_ids, (0..3).map(|index| format!("new-{index}")).collect::<Vec<_>>());
      assert_eq!(store.read_metadata_fresh(session_id).unwrap().unwrap().archive_offset, 6);
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 9);
      assert_eq!(ids(&store.load_all_facts(session_id).unwrap()), {
        let mut all: Vec<String> = (0..6).map(|index| format!("old-{index}")).collect();
        all.extend((0..3).map(|index| format!("new-{index}")));
        all
      });
      let appended = store
        .append_chat_event(session_id, json!({"type": "user", "content": "after", "id": "after-1"}))
        .await
        .unwrap();
      let _ = appended;
      // Global index 9 is the first appended event after six archived rows and three retained rows.
      assert_eq!(store.load_chat_events_range(session_id, 9, 10).unwrap().0[0]["id"].as_str(), Some("after-1"));
    }

    /// Nothing archived, no archive file, the offset stays 0.
    #[tokio::test]
    async fn archiving_without_old_events_is_a_noop() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{\"id\": \"future\", \"timestamp\": \"2026-05-10T01:00:00+00:00\"}\n").unwrap();
      let archive =
        store.archive_events_before(session_id, UtcDateTime::parse("2026-05-10T00:00:00Z").unwrap()).await.unwrap();
      assert!(archive.is_none());
      assert_eq!(store.read_metadata_fresh(session_id).unwrap().unwrap().archive_offset, 0);
      assert_eq!(store.load_chat_events_sync(session_id).unwrap().len(), 1);
    }

    /// Blank and malformed lines consume an index, a CRLF pair terminates one line, and the final
    /// line carries no newline.
    #[tokio::test]
    async fn range_reads_number_physical_lines_when_archive_offset_is_positive() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let mut body = String::new();
      for index in 0..6 {
        body.push_str(&format!("{{\"id\": \"old-{index}\", \"timestamp\": \"2025-02-01T00:00:00+00:00\"}}\n"));
      }
      std::fs::write(&path, body).unwrap();
      store.archive_events_before(session_id, UtcDateTime::parse("2025-02-03T00:00:00Z").unwrap()).await.unwrap();

      std::fs::write(&path, b"{\"id\": \"a0\"}\n\n{bad json\n{\"id\": \"a1\"}\r\n{\"id\": \"a2\"}\n{\"id\": \"a3\"}")
        .unwrap();
      let spec: Vec<Option<&str>> = vec![Some("a0"), None, None, Some("a1"), Some("a2"), Some("a3")];
      let expected = |start: usize, end: usize| -> Vec<String> {
        spec
          .iter()
          .skip(start.max(6) - 6)
          .take(end.saturating_sub(start))
          .filter_map(|slot| *slot)
          .map(str::to_string)
          .collect()
      };
      for (start, end) in [(6usize, 7usize), (7, 9), (8, 10), (6, 10), (9, 12), (11, 15), (7, 7)] {
        let (events, has_more) = store.load_chat_events_range(session_id, start, end).unwrap();
        assert_eq!(ids(&events), expected(start, end), "window [{start}, {end})");
        assert_eq!(has_more, start > 0, "window [{start}, {end})");
      }
    }

    /// The unarchived cold path numbers physical lines (`ndjson.parse_ndjson_range`'s islice),
    /// and the warm cache numbers its own parsed-event indices.
    #[tokio::test]
    async fn unarchived_range_reads_cold_numbers_physical_lines_and_warm_numbers_parsed_events() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, b"{\"id\": \"a\"}\n\n{bad\n{\"id\": \"b\"}\n{\"id\": \"c\"}").unwrap();

      let (cold, has_more) = store.load_chat_events_range(session_id, 3, 5).unwrap();
      assert_eq!(ids(&cold), vec!["b", "c"]);
      assert!(has_more);
      // The blank and the malformed line each consumed a physical index.
      let (cold_head, _) = store.load_chat_events_range(session_id, 1, 3).unwrap();
      assert!(cold_head.is_empty());

      store.load_chat_events_sync(session_id).unwrap();
      let (warm, _) = store.load_chat_events_range(session_id, 1, 2).unwrap();
      assert_eq!(ids(&warm), vec!["b"]);
      let (warm_end, _) = store.load_chat_events_range(session_id, 2, 6).unwrap();
      assert_eq!(ids(&warm_end), vec!["c"]);
    }

    /// A page that ends at the log's end reads the tail window. A page far inside the log seeks to its line index. Each
    /// reads only its own lines and serves its slots in the whole-file numbering. A blank line, a malformed line and a
    /// final line without a newline each keep their index.
    #[tokio::test]
    async fn an_unarchived_page_reads_only_the_lines_it_serves() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let padding = "x".repeat(60);
      let mut body = String::new();
      let mut padded = 0usize;
      while body.len() < 3 * TAIL_WINDOW_SIZE {
        body.push_str(&format!("{{\"id\": \"e{padded}\", \"content\": \"{padding}\"}}\n"));
        padded += 1;
      }
      body.push_str("{\"id\": \"last-a\"}\n\n{bad\n{\"id\": \"last-b\"}\n{\"id\": \"last-c\"}");
      let total = padded + 5;
      std::fs::write(&path, &body).unwrap();

      // The slots the file holds, by construction: the padded ids, then the tail's five slots of which two parse to
      // nothing.
      let want = |start: usize, end: usize| -> Vec<String> {
        (start..end)
          .filter_map(|slot| match slot {
            slot if slot < padded => Some(format!("e{slot}")),
            slot if slot == padded => Some("last-a".to_string()),
            slot if slot == padded + 3 => Some("last-b".to_string()),
            slot if slot == padded + 4 => Some("last-c".to_string()),
            _ => None,
          })
          .collect()
      };
      for take in [1usize, 2, 3, 5, 40] {
        let start = total - take;
        let (events, has_more) = store.load_chat_events_range(session_id, start, total).unwrap();
        assert_eq!(ids(&events), want(start, total), "tail of {take} slots");
        assert_eq!(has_more, start > 0);
      }
      let read = lock(&store.event_read_caches, "event read cache mutex").live_range_bytes_read;
      assert!(read <= 5 * TAIL_WINDOW_SIZE, "the newest pages read {read} bytes of a {} B log", body.len());
      let tail_reads = lock(&store.event_read_caches, "event read cache mutex").tail_window_reads;
      assert!(tail_reads > 0, "the newest pages read the tail window");

      // A range that ends before the log's end keeps the whole-file numbering.
      let (middle, _) = store.load_chat_events_range(session_id, total - 60, total - 30).unwrap();
      assert_eq!(ids(&middle), want(total - 60, total - 30));
      // A page far inside the log is outside the tail window. So the read seeks to the nearest checkpoint of its line
      // index. It reads its own lines, one line per slot, in the whole-file numbering. The read is the page plus at
      // most one stride.
      let before = lock(&store.event_read_caches, "event read cache mutex").live_range_bytes_read;
      let tail_before = lock(&store.event_read_caches, "event read cache mutex").tail_window_reads;
      let parsed_before = lock(&store.event_read_caches, "event read cache mutex").live_range_lines_parsed;
      let start = total / 2;
      let (deep, _) = store.load_chat_events_range(session_id, start, start + 30).unwrap();
      let caches = lock(&store.event_read_caches, "event read cache mutex");
      let deep_read = caches.live_range_bytes_read - before;
      let tail_reads = caches.tail_window_reads - tail_before;
      let parsed = caches.live_range_lines_parsed - parsed_before;
      drop(caches);
      assert_eq!(ids(&deep), want(start, start + 30));
      assert!(
        deep_read < (LINE_INDEX_STRIDE + 32) * 128,
        "the deep page read {deep_read} bytes of a {} B log",
        body.len()
      );
      assert_eq!(tail_reads, 0, "the deep page is outside the tail window, so its read is skipped");
      assert_eq!(parsed, 30, "the deep page parses its own lines, not the stride before them");
      // The page at the log's start is one checkpoint away from it, and it matches too.
      let (head, _) = store.load_chat_events_range(session_id, 0, 3).unwrap();
      assert_eq!(ids(&head), want(0, 3));
    }

    /// `fact_history` composition: the archived count is the total event count minus the live
    /// count. Archive files beyond that count stay unread — one stale archive row beyond the
    /// offset never reaches the facts.
    #[tokio::test]
    async fn load_all_facts_stops_reading_archives_at_the_archive_offset() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      let archive_dir = path.parent().unwrap().join("archives");
      std::fs::create_dir_all(&archive_dir).unwrap();
      let mut archive_body = String::new();
      for index in 0..4 {
        archive_body.push_str(&format!("{{\"id\": \"archived-{index}\"}}\n"));
      }
      std::fs::write(archive_dir.join("chat_events.2025-W06.jsonl"), archive_body).unwrap();
      std::fs::write(&path, b"{\"id\": \"live-0\"}\n{\"id\": \"live-1\"}\n{\"id\": \"live-2\"}\n").unwrap();

      let mut meta = store.read_metadata_fresh(session_id).unwrap().unwrap();
      meta.archive_offset = 2;
      let metadata_path = store.metadata_path(session_id);
      std::fs::write(&metadata_path, meta.to_json_string(&store.slots, true)).unwrap();

      let facts = store.load_all_facts(session_id).unwrap();
      assert_eq!(ids(&facts), ["archived-0", "archived-1", "live-0", "live-1", "live-2"]);
    }

    #[tokio::test]
    async fn history_view_chains_archived_and_live_events_without_cloning_live_values() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      let archive_dir = path.parent().unwrap().join("archives");
      std::fs::create_dir_all(&archive_dir).unwrap();
      std::fs::write(
        archive_dir.join("chat_events.2025-W06.jsonl"),
        b"{\"id\":\"archived-0\"}\n{\"id\":\"archived-1\"}\n",
      )
      .unwrap();
      std::fs::write(&path, b"{\"id\":\"live-0\"}\n{\"id\":\"live-1\"}\n{\"id\":\"live-2\"}\n").unwrap();
      let mut meta = store.read_metadata_fresh(session_id).unwrap().unwrap();
      meta.archive_offset = 2;
      let metadata_path = store.metadata_path(session_id);
      std::fs::write(&metadata_path, meta.to_json_string(&store.slots, true)).unwrap();
      let before = store.history_work();

      let history = store.load_all_facts_view_sync(session_id).unwrap();

      assert_eq!(history.len(), 5);
      let event_ids = history.iter().map(|event| event["id"].as_str().unwrap()).collect::<Vec<_>>();
      assert_eq!(event_ids, ["archived-0", "archived-1", "live-0", "live-1", "live-2"]);
      assert_eq!(store.history_work().owned_event_clones - before.owned_event_clones, 0);
    }

    /// The count is the archive offset plus the live file's physical lines, an unterminated final
    /// line included.
    #[tokio::test]
    async fn event_count_is_the_offset_plus_physical_live_lines() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, b"{\"id\": \"a\"}\n{bad}\n\n{\"id\": \"b\"}").unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 4);
    }

    /// The count follows a line appended outside the store.
    #[tokio::test]
    async fn event_count_recounts_after_an_external_append() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n").unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
      let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
      std::io::Write::write_all(&mut file, b"{\"i\": 5}\n").unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 6);
    }

    /// A store append carries the count memo to the signature its line makes, so the next count reads no bytes.
    #[tokio::test]
    async fn event_count_follows_a_store_append_without_reading_the_log_again() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let body = "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n";
      std::fs::write(&path, body).unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
      let counted = store.event_read_caches.lock().unwrap().count_bytes_read;
      assert_eq!(counted, body.len(), "the first count reads the whole log");

      store.append_chat_event(session_id, serde_json::json!({"type": "user", "content": "next"})).await.unwrap();

      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 6);
      assert_eq!(
        store.event_read_caches.lock().unwrap().count_bytes_read,
        counted,
        "the append carried the memo forward, so the count did not read the log again"
      );
    }

    /// A memo entry an outside writer moved the log past is not carried forward by a later store append.
    #[tokio::test]
    async fn event_count_counts_the_file_after_an_outside_append_and_a_store_append() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n").unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
      let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
      std::io::Write::write_all(&mut file, b"{\"i\": 5}\n{\"i\": 6}\n").unwrap();

      store.append_chat_event(session_id, serde_json::json!({"type": "user", "content": "next"})).await.unwrap();

      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 8);
    }

    /// An appended line after a final line without a newline starts a line of its own, so the count grows.
    #[tokio::test]
    async fn event_count_grows_when_an_append_follows_an_unterminated_line() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}").unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 2);

      store.append_chat_event(session_id, serde_json::json!({"type": "user", "content": "next"})).await.unwrap();

      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 3, "the appended line starts after a separator");
    }

    /// A writer that moves the file during the store's append leaves the count memo untended.
    #[tokio::test]
    async fn event_count_ignores_a_count_the_append_did_not_wholly_make() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{\"i\": 0}\n{\"i\": 1}\n{\"i\": 2}\n{\"i\": 3}\n{\"i\": 4}\n").unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 5);
      let before = file_signature(&path).unwrap().unwrap().1;
      let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
      std::io::Write::write_all(&mut file, b"{\"i\": 5}\n{\"i\": 6}\n").unwrap();

      store.record_appended_line_count(&path, Some(before), 10).unwrap();

      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 7);
    }

    /// The append's own line opens the index's next checkpoint, and a range that starts there reads from it.
    #[test]
    fn an_append_records_the_line_index_checkpoint_its_line_opens() {
      for terminated in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let store = test_store(home.path());
        let session_id = "synthetic-session";
        seed_metadata(&store, session_id);
        let path = store.chat_events_path(session_id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body: String = (0..LINE_INDEX_STRIDE).map(|line| format!("{{\"id\": \"{line}\"}}\n")).collect();
        if !terminated {
          body.pop();
        }
        std::fs::write(&path, &body).unwrap();
        assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), LINE_INDEX_STRIDE);
        let before = file_signature(&path).unwrap().unwrap().1;
        let written = append_event(&path, &serde_json::json!({"id": "appended"})).unwrap();

        store.record_appended_line_count(&path, Some(before), written).unwrap();

        assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), LINE_INDEX_STRIDE + 1);
        let signature = file_signature(&path).unwrap().unwrap().1;
        let index = store.event_read_caches.lock().unwrap().count.fresh(&path, signature).unwrap();
        let separator = u64::from(!terminated);
        assert_eq!(index.checkpoints.last(), Some(&(LINE_INDEX_STRIDE, before.size + separator)));
        let (events, _) = store.load_chat_events_range(session_id, LINE_INDEX_STRIDE, LINE_INDEX_STRIDE + 1).unwrap();
        assert_eq!(ids(&events), vec!["appended"]);
      }
    }

    /// A range-built index can leave its last checkpoint short of a multiple of the stride. So an appended line whose
    /// own number is not a multiple still opens a checkpoint a stride after that one. Every page starts less than a
    /// stride from its checkpoint.
    #[test]
    fn an_append_opens_a_checkpoint_a_stride_after_the_last_one() {
      let mut index = LineIndex { count: 129, checkpoints: vec![(0, 0), (1, 1), (65, 4096), (66, 4200)] };
      index.record_append(8_192);
      index.record_append(8_300);
      index.record_append(8_400);
      assert_eq!(index.count, 132);
      let checkpoint_lines: Vec<usize> = index.checkpoints.iter().map(|(line, _)| *line).collect();
      assert_eq!(checkpoint_lines, vec![0, 1, 65, 66, 130]);
      for line in 0..index.count {
        let (checkpoint, _) = index.checkpoint_at(line);
        assert!(
          line - checkpoint < LINE_INDEX_STRIDE,
          "line {line} starts {} lines after checkpoint {checkpoint}",
          line - checkpoint
        );
      }
    }

    #[test]
    fn tail_reads_and_parses_only_its_bounded_window_then_hits_the_stat_memo() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let mut body = String::new();
      for index in 0..30_000 {
        body.push_str(&format!("{{\"id\": \"event-{index}\", \"content\": \"{}\"}}\n", "x".repeat(48)));
      }
      std::fs::write(&path, body).unwrap();

      let (tail, total, has_more) = store.load_chat_events_tail(session_id, 10).unwrap();
      assert_eq!(total, 30_000);
      assert!(has_more);
      assert_eq!(tail.first().unwrap()["id"].as_str(), Some("event-29990"));
      assert_eq!(tail.last().unwrap()["id"].as_str(), Some("event-29999"));
      let (bytes, parsed) = {
        let caches = store.event_read_caches.lock().unwrap();
        (caches.tail_bytes_read, caches.tail_lines_parsed)
      };
      assert!(bytes <= TAIL_WINDOW_SIZE);
      assert_eq!(parsed, 10);

      assert_eq!(store.load_chat_events_tail(session_id, 10).unwrap().0, tail);
      let caches = store.event_read_caches.lock().unwrap();
      assert_eq!(caches.tail_bytes_read, bytes);
      assert_eq!(caches.tail_lines_parsed, parsed);
    }

    #[test]
    fn first_page_after_recovery_eviction_reuses_state_and_parses_only_the_tail() {
      const EVENT_COUNT: usize = 3_000;
      const TEXT_PADDING: usize = 180;

      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let padding = "x".repeat(TEXT_PADDING);
      let mut body = String::with_capacity(EVENT_COUNT * (TEXT_PADDING + 32));
      use std::fmt::Write as _;
      for index in 0..EVENT_COUNT {
        writeln!(body, "{{\"id\":\"event-{index}\",\"text\":\"{padding}\"}}").unwrap();
      }
      std::fs::write(&path, body).unwrap();
      assert!(std::fs::metadata(&path).unwrap().len() > TAIL_WINDOW_SIZE as u64);

      store.node_facts(session_id).unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), EVENT_COUNT);
      store.evict_recovery_history(session_id);
      let reads = store.history_work().file_reads;

      let (tail, total, more) = store.load_chat_events_tail(session_id, 10).unwrap();
      assert_eq!(total, EVENT_COUNT);
      assert!(more);
      let first_tail_id = format!("event-{}", EVENT_COUNT - 10);
      assert_eq!(tail.first().unwrap()["id"].as_str(), Some(first_tail_id.as_str()));
      let (bytes, parsed) = {
        let caches = store.event_read_caches.lock().unwrap();
        (caches.tail_bytes_read, caches.tail_lines_parsed)
      };
      assert!(bytes <= TAIL_WINDOW_SIZE);
      assert_eq!(parsed, 10);

      store.node_state(session_id).unwrap();
      assert_eq!(
        store.history_work().file_reads,
        reads,
        "the sealed state answers after the first page without a full read"
      );
    }

    #[test]
    fn archive_range_reuses_file_parse_and_directory_walk_memos() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      let archive_dir = store.session_dir(session_id).join("data").join("archives");
      std::fs::create_dir_all(&archive_dir).unwrap();
      std::fs::write(archive_dir.join("chat_events.2025-W05.jsonl"), "{\"id\": \"first\"}\n").unwrap();
      std::fs::write(archive_dir.join("chat_events.2025-W06.jsonl"), "{\"id\": \"second\"}\n").unwrap();

      assert_eq!(shared_ids(&store.load_archive_range(session_id, 0, 1).unwrap()), ["first"]);
      assert_eq!(shared_ids(&store.load_archive_range(session_id, 0, 1).unwrap()), ["first"]);
      let caches = store.event_read_caches.lock().unwrap();
      assert_eq!(caches.archive_file_reads, 1);
      assert_eq!(caches.archive_dir_walks, 1);
    }

    #[test]
    fn archived_live_range_parses_only_requested_suffix_and_reuses_it() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      let mut meta = SessionMetadata::new(session_id, "seed", crate::metadata::TaskProfile::Manager);
      meta.archive_offset = 1;
      let metadata_path = store.metadata_path(session_id);
      std::fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
      std::fs::write(&metadata_path, meta.to_json_string(&store.slots, true)).unwrap();
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      const EVENT_COUNT: usize = 30_000;
      let filler = format!("{{\"id\": \"earlier\", \"content\": \"{}\"}}\n", "x".repeat(48));
      let mut body = String::with_capacity(filler.len() * EVENT_COUNT);
      for _ in 0..EVENT_COUNT - 10 {
        body.push_str(&filler);
      }
      for index in EVENT_COUNT - 10..EVENT_COUNT {
        body.push_str(&format!("{{\"id\": \"live-{index}\", \"content\": \"{}\"}}\n", "x".repeat(48)));
      }
      std::fs::write(&path, body).unwrap();

      let (page, _) = store.load_chat_events_range(session_id, 1 + EVENT_COUNT - 10, 1 + EVENT_COUNT).unwrap();
      assert_eq!(ids(&page).first().unwrap(), "live-29990");
      assert_eq!(page.len(), 10);
      let (bytes, parsed) = {
        let caches = store.event_read_caches.lock().unwrap();
        (caches.live_range_bytes_read, caches.live_range_lines_parsed)
      };
      assert!(bytes <= TAIL_WINDOW_SIZE);
      assert_eq!(parsed, 10);

      assert_eq!(store.load_chat_events_range(session_id, 1 + 29_990, 1 + 30_000).unwrap().0, page);
      let caches = store.event_read_caches.lock().unwrap();
      assert_eq!(caches.live_range_bytes_read, bytes);
      assert_eq!(caches.live_range_lines_parsed, parsed);
    }

    #[test]
    fn live_range_memo_returns_the_shared_parsed_lines() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, b"{\"id\":\"first\"}\n{\"id\":\"second\"}\n").unwrap();

      let first = store.live_range_lines(session_id, 1).unwrap().0;
      let second = store.live_range_lines(session_id, 1).unwrap().0;

      assert!(Arc::ptr_eq(&first, &second), "memo hits share the parsed suffix instead of cloning its events");
    }

    #[test]
    fn physical_event_count_memo_reads_bytes_once_and_recounts_after_append() {
      let home = tempfile::tempdir().unwrap();
      let store = test_store(home.path());
      let session_id = "synthetic-session";
      seed_metadata(&store, session_id);
      let path = store.chat_events_path(session_id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, "{\"i\": 0}\n".repeat(10_000)).unwrap();

      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 10_000);
      let bytes = store.event_read_caches.lock().unwrap().count_bytes_read;
      assert!(bytes > 0);
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 10_000);
      assert_eq!(store.event_read_caches.lock().unwrap().count_bytes_read, bytes);

      let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
      std::io::Write::write_all(&mut file, b"{\"i\": 10000}\n").unwrap();
      assert_eq!(store.get_chat_event_count_sync(session_id).unwrap(), 10_001);
      assert!(store.event_read_caches.lock().unwrap().count_bytes_read > bytes);
    }

    /// A count split across ranges is the count the whole file gives. This holds for lines that cross every range
    /// boundary, and for a final line without a newline. Every range split's checkpoints name a real line start.
    #[test]
    fn a_line_index_split_across_ranges_matches_the_whole_file() {
      let home = tempfile::tempdir().unwrap();
      let path = home.path().join("events.jsonl");
      let body: String = (0..10_000).map(|line| format!("{{\"i\": {line}}}\n")).collect();
      std::fs::write(&path, &body).unwrap();
      let line_starts = |bytes: &[u8]| -> Vec<u64> {
        let mut starts = vec![0u64];
        starts.extend(memchr_iter(b'\n', bytes).map(|index| u64::try_from(index).unwrap() + 1));
        starts
      };
      for ranges in [1, 2, 3, 7, MAX_COUNT_CORES] {
        let file = std::fs::File::open(&path).unwrap();
        let len = u64::try_from(body.len()).unwrap();
        let (index, read) = count_lines_in_ranges(&file, len, ranges, &path).unwrap();
        assert_eq!(index.count, 10_000, "{ranges} ranges");
        assert_eq!(read, body.len(), "{ranges} ranges");
        let starts = line_starts(body.as_bytes());
        for (line, byte) in &index.checkpoints {
          assert_eq!(starts[*line], *byte, "{ranges} ranges: line {line} starts at {byte}");
        }
        assert_eq!(index.checkpoints[0], (0, 0));
      }

      let unterminated = format!("{body}{{\"i\": 10000}}");
      std::fs::write(&path, &unterminated).unwrap();
      let file = std::fs::File::open(&path).unwrap();
      let len = u64::try_from(unterminated.len()).unwrap();
      let starts = line_starts(unterminated.as_bytes());
      for ranges in [1, 4] {
        let (index, _) = count_lines_in_ranges(&file, len, ranges, &path).unwrap();
        assert_eq!(index.count, 10_001, "{ranges} ranges");
        for (line, byte) in &index.checkpoints {
          assert_eq!(starts[*line], *byte, "{ranges} ranges: line {line} starts at {byte}");
        }
      }
    }
  }
}
