use charliebot_core::off_worker::off_worker;
use std::fs;
use std::io::ErrorKind;
use std::ops::Range;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use charliebot_core::event_types;
use charliebot_core::fsutil::{self, FileBytes};
use serde_json::Value;

#[cfg(test)]
use crate::chat_events::append_event;
use crate::chat_events::is_chat_events_archive;
use crate::compact::CompactValue;
use crate::event_state::TYPE_HEAD_PROOF_BYTES;
pub(crate) use crate::event_types::FileIdentity;
pub use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::layout;
use crate::lock::lock;
#[cfg(test)]
use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::ndjson;
use crate::read_memos::{stamped_file_signature, stamped_signature_of};
use crate::request_probe;
use crate::run_logs;
use crate::store::{CachedChatEvents, HistoryWork};
use crate::{ControlGuard, Store, StoreResult};

/// The whole-log chat-events load size over which a load logs its file, size and wall time. Loads under it never
/// log, so the log grows only on the boot's large reads.
pub(crate) const WHOLE_LOG_LOGGED_BYTES: u64 = 1_000_000;

/// Archived event values plus the live history's shared cache, traversed without cloning live events.
pub struct ChatEventHistory {
  pub(crate) archived: Vec<SharedChatEvent>,
  pub(crate) live: Arc<Vec<SharedChatEvent>>,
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
  Cached {
    generation: u64,
    identity: Arc<()>,
    events: Arc<Vec<SharedChatEvent>>,
    indices: Arc<Vec<usize>>,
  },
  Cold(Option<FileIdentity>),
}

pub(crate) type LiveEventSnapshot = (u64, Arc<()>, Arc<Vec<SharedChatEvent>>);

impl LiveHistory {
  /// The history that a caller holding the session's event cache lock sees: the cached list, or the log identity while
  /// the cache is cold.
  pub(crate) fn under_cache_lock(
    cache: &Option<CachedChatEvents>,
    identity: Option<FileIdentity>,
  ) -> Self {
    match cache {
      Some(cached) => LiveHistory::Cached {
        generation: cached.generation,
        identity: Arc::clone(&cached.identity),
        events: Arc::clone(&cached.events),
        indices: Arc::clone(&cached.indices),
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
  pub range: Range<usize>,
  /// Each event's global index, parallel to `events`, when the range borrows the cache: cached events carry no
  /// stamp, so index-space consumers read it here. `None` when the range was freshly read, whose events carry
  /// their `event_index` stamps.
  pub indices: Option<Arc<Vec<usize>>>,
}

impl Store {
  /// Append one control fact while the caller holds the tree-wide control lock, then notify the sidebar of its type.
  /// The fact's data sync defers to the guard's [`ControlGuard::release`].
  pub async fn append_control_fact(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    event: Value,
  ) -> StoreResult<ChatEvent> {
    let event = self.append_chat_event_locked(guard, session_id, event)?;
    self.notify_task_tree_changed(session_id).await;
    Ok(event)
  }

  /// Read the live event log, using the in-memory parsed-event cache after the first read.
  #[track_caller]
  pub fn load_chat_events_sync(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    let events = self.load_chat_events_shared_sync(session_id)?;
    self.history_work.owned_event_clones.fetch_add(events.len() as u64, Ordering::Relaxed);
    Ok(events.iter().map(|event| event.as_ref().clone()).collect())
  }

  /// Read the cached event list as an immutable shared snapshot.
  #[track_caller]
  pub fn load_chat_events_shared_sync(
    &self,
    session_id: &str,
  ) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    Ok(self.load_chat_events_shared_indexed_sync(session_id)?.0)
  }

  /// The cached live events and their cache generation, read under one lock so the pair is consistent.
  #[track_caller]
  pub(crate) fn live_events_with_generation(
    &self,
    session_id: &str,
  ) -> StoreResult<LiveEventSnapshot> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let (events, _) = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    let cached = cache.as_ref().expect("event cache entry was loaded above");
    Ok((cached.generation, Arc::clone(&cached.identity), events))
  }

  /// Load the live events for a recovery fold, checking cancellation between physical NDJSON lines.
  #[track_caller]
  pub(crate) fn live_events_with_generation_until(
    &self,
    session_id: &str,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<LiveEventSnapshot>> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let Some((events, _)) =
      self.load_chat_events_shared_locked_until(session_id, &mut cache, should_stop)?
    else {
      return Ok(None);
    };
    let cached = cache.as_ref().expect("event cache entry was loaded above");
    Ok(Some((cached.generation, Arc::clone(&cached.identity), events)))
  }

  /// The cached live events, or the log file's identity while the cache is cold. This read does not fill the cache, so
  /// a cold cache stays cold after it.
  ///
  /// The identity is read under the session lock that every append holds, so it names a file that holds every event
  /// appended before the read.
  pub(crate) fn live_history(&self, session_id: &str) -> StoreResult<LiveHistory> {
    let cache_entry = self.events_cache_entry(session_id);
    let cache = match self.loading_marks.lock_unless_loading(session_id, &cache_entry) {
      Ok(cache) => cache,
      Err(identity) => return Ok(LiveHistory::Cold(Some(identity))),
    };
    match cache.as_ref() {
      Some(cached) => {
        #[cfg(test)]
        self.history_reads.fetch_add(1, Ordering::Relaxed);
        Ok(LiveHistory::Cached {
          generation: cached.generation,
          identity: Arc::clone(&cached.identity),
          events: Arc::clone(&cached.events),
          indices: Arc::clone(&cached.indices),
        })
      }
      None => Ok(LiveHistory::Cold(request_probe::history_stat(|| {
        FileIdentity::read(&self.chat_events_path(session_id))
      })?)),
    }
  }

  /// Whether [`Store::live_history`] would answer [`LiveHistory::Cached`]. This read stats no file and adds no cache
  /// entry, so the index build asks it for every session.
  pub(crate) fn holds_cached_history(&self, session_id: &str) -> bool {
    if self.loading_marks.of(session_id).is_some() {
      return false;
    }
    let entry = lock(&self.events_cache, "event cache mutex").get(session_id).cloned();
    entry.is_some_and(|entry| lock(&entry, "session event cache mutex").is_some())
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
    request_probe::note(|probe| probe.history_reads += 1);
    off_worker(|| -> StoreResult<(Option<T>, u64)> {
      self.history_fact_walks.fetch_add(1, Ordering::Relaxed);
      let live_path = self.chat_events_path(session_id);
      let (value, mut examined) =
        visit_file_facts_between(&live_path, 0, live_end, types, &mut visit)?;
      #[cfg(test)]
      self.history_fact_walk_live_bytes.fetch_add(examined, Ordering::Relaxed);
      if value.is_some() {
        return Ok((value, examined));
      }
      let archives = self.archive_paths(session_id)?;
      let newest_first = archives.iter().rev();
      for archive in newest_first {
        let len = match request_probe::history_stat(|| fs::metadata(archive)) {
          Ok(metadata) => metadata.len(),
          Err(error) if error.kind() == ErrorKind::NotFound => continue,
          Err(error) => return Err(crate::path_error(archive, error)),
        };
        self.history_fact_walk_archives.fetch_add(1, Ordering::Relaxed);
        let (value, bytes) = visit_file_facts_between(archive, 0, len, types, &mut visit)?;
        self.history_fact_walk_archive_bytes.fetch_add(bytes, Ordering::Relaxed);
        examined += bytes;
        if value.is_some() {
          return Ok((value, examined));
        }
      }
      Ok((None, examined))
    })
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
      checkpoint_parses: self.history_work.checkpoint_parses.load(Ordering::Relaxed),
    }
  }

  /// Read the live event cache from `covered` when its identity still matches, otherwise from the beginning.
  #[track_caller]
  pub fn load_chat_events_delta_sync(
    &self,
    session_id: &str,
    known_generation: Option<u64>,
    covered: usize,
  ) -> StoreResult<ChatEventsDelta> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let _ = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    let cached = cache.as_ref().expect("event cache entry was loaded above");
    let start_index =
      if known_generation == Some(cached.generation) && covered <= cached.events.len() {
        covered
      } else {
        0
      };
    Ok(ChatEventsDelta {
      generation: cached.generation,
      start_index,
      event_count: cached.events.len(),
      events: Arc::clone(&cached.events),
    })
  }

  /// The live events and the `archive_offset` that together name one history, read under the session's event-cache
  /// lock, which a recycle holds while it moves lines.
  ///
  /// The lock is released on return, so a caller reads the archives without it. Archive files only grow, so the first
  /// `archive_offset` events stay the same, and a status read does not wait for an archive parse that takes seconds.
  #[track_caller]
  pub(crate) fn live_events_with_archive_offset(
    &self,
    session_id: &str,
  ) -> StoreResult<(Arc<Vec<SharedChatEvent>>, usize)> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let (live, _) = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    Ok((live, self.read_archive_offset(session_id)?))
  }

  /// Read archived facts and the live events, sharing the live cache when no archive is present.
  ///
  /// Cached events are stored form — the cache keeps no read-time `event_index` stamp — so fact history
  /// never carries one, as the archive events never do.
  #[track_caller]
  pub fn load_all_facts_shared_sync(
    &self,
    session_id: &str,
  ) -> StoreResult<Arc<Vec<SharedChatEvent>>> {
    let (live, archive_offset) = self.live_events_with_archive_offset(session_id)?;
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
  #[track_caller]
  pub fn load_all_facts_view_sync(&self, session_id: &str) -> StoreResult<ChatEventHistory> {
    self.history_work.event_history_views.fetch_add(1, Ordering::Relaxed);
    let (live, archive_offset) = self.live_events_with_archive_offset(session_id)?;
    let archived = if archive_offset == 0 {
      Vec::new()
    } else {
      self.load_archive_range(session_id, 0, archive_offset)?
    };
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
    let bytes =
      run_logs::stored_metadata(path).ok().flatten().map_or(0, |metadata| metadata.size());
    self.history_work.run_event_bytes_read.fetch_add(bytes, Ordering::Relaxed);
    Ok(events)
  }

  /// Read the latest live-log events without priming the event cache. The page is keyed by
  /// `(path, limit)` and `(mtime_ns, size)`, then read by seeking back from EOF in 512 KiB steps, doubling each step
  /// until the lines are in hand.
  ///
  /// `limit` counts physical lines, the index space [`Self::load_chat_events_range`] numbers: a blank or
  /// malformed line takes a slot of the page and parses to no event, and every returned event carries its
  /// stamped `event_index` (`archive_offset + line`). `total` is the live log's physical line count.
  pub fn load_chat_events_tail(
    &self,
    session_id: &str,
    limit: usize,
  ) -> StoreResult<(Vec<ChatEvent>, usize, bool)> {
    let path = self.chat_events_path(session_id);
    let Some((_, stamp)) = stamped_file_signature(&path)? else {
      return Ok((Vec::new(), 0, false));
    };
    let key = (path.clone(), limit);
    if let Some((events, total, has_more)) =
      lock(&self.event_read_caches, "event read cache mutex").tail.fresh(&key, stamp.signature)
    {
      return Ok((events.as_ref().clone(), total, has_more));
    }
    let total = self.count_chat_event_lines(&path, stamp)?;
    let has_more = total > limit;
    if limit == 0 || total == 0 {
      lock(&self.event_read_caches, "event read cache mutex").tail.record_settled(
        key,
        stamp,
        (Arc::new(Vec::new()), total, has_more),
      );
      return Ok((Vec::new(), total, has_more));
    }
    let take = limit.min(total);
    let first = total - take;
    let archive_offset = self.read_archive_offset(session_id)?;
    // The tail window answers the newest page without parsing the log's head; a page past that window
    // seeks to the line index's nearest checkpoint, as the range read's unarchived cold path does.
    let (events, bytes_read) = match self.live_tail_lines_newline_split(session_id, first)? {
      Some((lines, bytes_read)) => {
        (slice_live_lines_stamped(&lines, first, 0, take, archive_offset), bytes_read)
      }
      None => {
        let (lines, first_line, bytes_read) =
          self.live_lines_from_checkpoint(session_id, first, total)?;
        (
          slice_live_lines_stamped(
            &lines,
            first_line,
            first.saturating_sub(first_line),
            take,
            archive_offset,
          ),
          bytes_read,
        )
      }
    };
    #[cfg(test)]
    {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      caches.tail_bytes_read += bytes_read;
      caches.tail_lines_parsed += take;
    }
    #[cfg(not(test))]
    let _ = bytes_read;
    let events = Arc::new(events);
    lock(&self.event_read_caches, "event read cache mutex").tail.record_settled(
      key,
      stamp,
      (Arc::clone(&events), total, has_more),
    );
    Ok((events.as_ref().clone(), total, has_more))
  }

  /// Read all durable facts, archived segments first and the live log last, composed the way
  /// `task_sessions.fact_history` composes it. The archived events are the range read from 0 to the archive
  /// offset, and archive files beyond that count stay unread.
  #[track_caller]
  pub fn load_all_facts(&self, session_id: &str) -> StoreResult<Vec<ChatEvent>> {
    let live = self.load_chat_events_sync(session_id)?;
    let archived_count = self.read_archive_offset(session_id)?;
    let events = if archived_count == 0 {
      live
    } else {
      let mut events = self.load_chat_events_range(session_id, 0, archived_count)?.0;
      events.extend(live);
      events
    };
    Ok(events)
  }

  /// Read the global event-index range `[start, end)` with each event stamped by its `event_index`, and say whether
  /// earlier indices exist. The unstamped read is [`Self::load_chat_events_range`].
  ///
  /// Global indices are `archive_offset + line_in_live_file` everywhere: archive reads number the archive
  /// files' lines, and live reads number physical `\n` lines, so a blank or a malformed line consumes its
  /// index and parses to nothing. Every returned event carries its stamped `event_index`.
  pub fn load_chat_events_range_indexed(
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
      return Ok((self.load_archive_events_stamped(session_id, start, end)?, start > 0));
    }
    if start >= archive_offset {
      let rel_start = start - archive_offset;
      let rel_end = end - archive_offset;
      let events = if archive_offset > 0 {
        if rel_start == 0 {
          // The live head reads through the line index's checkpoint, bounded by the page's end rather than the
          // whole-file parse `live_range_lines` falls back to at line 0.
          let (lines, first_line, _) = self.live_lines_from_checkpoint(session_id, 0, rel_end)?;
          slice_live_lines_stamped(&lines, first_line, 0, rel_end, archive_offset)
        } else {
          let (lines, first_line) = self.live_range_lines(session_id, rel_start)?;
          slice_live_lines_stamped(
            &lines,
            first_line,
            rel_start.saturating_sub(first_line),
            rel_end.saturating_sub(first_line),
            archive_offset,
          )
        }
      } else {
        // The tail window answers the newest page without parsing the log's head. A page past that window seeks to
        // the line index's nearest checkpoint. It reads from there, so it costs the lines from that checkpoint
        // rather than every line before the page.
        match self.live_tail_lines_newline_split(session_id, rel_start)? {
          Some((lines, _)) => {
            slice_live_lines_stamped(&lines, rel_start, 0, rel_end - rel_start, 0)
          }
          None => {
            let (lines, first_line, _) =
              self.live_lines_from_checkpoint(session_id, rel_start, rel_end)?;
            slice_live_lines_stamped(
              &lines,
              first_line,
              rel_start.saturating_sub(first_line),
              rel_end.saturating_sub(first_line),
              0,
            )
          }
        }
      };
      return Ok((events, start > 0));
    }
    let mut out = self.load_archive_events_stamped(session_id, start, archive_offset)?;
    let live_end = end - archive_offset;
    let (lines, first_line, _) = self.live_lines_from_checkpoint(session_id, 0, live_end)?;
    out.extend(slice_live_lines_stamped(&lines, first_line, 0, live_end, archive_offset));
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
      let (events, _) = self.load_chat_events_range_indexed(session_id, start, end)?;
      let end = events.len();
      return Ok(SharedChatEventRange {
        events: Arc::new(events.into_iter().map(Arc::new).collect()),
        range: 0..end,
        indices: None,
      });
    }
    match self.live_history(session_id)? {
      LiveHistory::Cached { events, indices, .. } => {
        // `start` and `end` are global indices; the cached events carry none, so the range is found by the
        // parallel index vec: a blank or malformed line leaves a gap between positions and indices.
        let range_start = indices.partition_point(|index| *index < start);
        let range_end = indices.partition_point(|index| *index < end);
        Ok(SharedChatEventRange {
          events,
          range: range_start..range_end.max(range_start),
          indices: Some(indices),
        })
      }
      LiveHistory::Cold(_) => {
        let (events, _) = self.load_chat_events_range_indexed(session_id, start, end)?;
        let end = events.len();
        Ok(SharedChatEventRange {
          events: Arc::new(events.into_iter().map(Arc::new).collect()),
          range: 0..end,
          indices: None,
        })
      }
    }
  }

  /// Read one archive's parsed events. The directory and file stats ride the archive memos, which hold 16 entries.
  /// An unreadable file logs and contributes nothing.
  pub(crate) fn read_archive_file(
    &self,
    path: &Path,
    session_id: &str,
  ) -> Arc<Vec<SharedChatEvent>> {
    let stamp = match request_probe::history_stat(|| stamped_signature_of(path)) {
      Ok(stamp) => stamp,
      Err(error) => {
        tracing::debug!(session_id, path = %path.display(), error = %error, "archive_read_failed");
        return Arc::new(Vec::new());
      }
    };
    if let Some(events) = lock(&self.event_read_caches, "event read cache mutex")
      .archive_events
      .fresh(&path.to_path_buf(), stamp.signature)
    {
      return events;
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").archive_file_reads += 1;
    }
    request_probe::note(|probe| probe.history_reads += 1);
    #[cfg(test)]
    if let Some(hook) = lock(&self.event_read_hook, "event read hook mutex").clone() {
      hook();
    }
    match ndjson::read_file_compact(path) {
      Ok(events) => {
        let events = Arc::new(events.into_iter().map(Arc::new).collect());
        lock(&self.event_read_caches, "event read cache mutex").archive_events.record_settled(
          path.to_path_buf(),
          stamp,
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
    let stamp = match request_probe::history_stat(|| stamped_signature_of(path)) {
      Ok(stamp) => stamp,
      Err(error) => {
        tracing::debug!(session_id, path = %path.display(), error = %error, "archive_read_failed");
        return Some(Arc::new(Vec::new()));
      }
    };
    if let Some(events) = lock(&self.event_read_caches, "event read cache mutex")
      .archive_events
      .fresh(&path.to_path_buf(), stamp.signature)
    {
      return Some(events);
    }
    #[cfg(test)]
    {
      lock(&self.event_read_caches, "event read cache mutex").archive_file_reads += 1;
    }
    request_probe::note(|probe| probe.history_reads += 1);
    match ndjson::read_file_compact_until(path, should_stop) {
      Ok(Some(events)) => {
        let events = Arc::new(events.into_iter().map(Arc::new).collect());
        lock(&self.event_read_caches, "event read cache mutex").archive_events.record_settled(
          path.to_path_buf(),
          stamp,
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
    off_worker(|| -> StoreResult<Vec<SharedChatEvent>> {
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
    })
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

  /// Discard the parsed live-log cache after a rewrite.
  pub fn clear_chat_events_cache(&self, session_id: &str) {
    self.note_history_change();
    let cache_entry = lock(&self.events_cache, "event cache mutex").get(session_id).cloned();
    let Some(cache_entry) = cache_entry else { return };
    let mut cache = lock(&cache_entry, "session event cache mutex");
    *cache = None;
    lock(&self.event_cache_ledger, "event cache ledger mutex").forget(session_id);
  }

  /// Drop every parsed log after a failed fsync rolled lines back, since a cached list can still hold them. A second
  /// reader waits until the drop is done: marking the failure applied first would let it read a list not yet cleared.
  pub(crate) fn drop_caches_after_sync_failure(&self) {
    let failures = self.append_syncs.failures();
    let mut applied = lock(&self.sync_failures_applied, "applied sync failures mutex");
    if *applied == failures {
      return;
    }
    let sessions =
      lock(&self.events_cache, "event cache mutex").keys().cloned().collect::<Vec<_>>();
    for session_id in sessions {
      self.clear_chat_events_cache(&session_id);
    }
    self.invalidate_tree_index_for("append_sync_failed");
    *applied = failures;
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

  #[cfg(test)]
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
    let stamp = match stamped_signature_of(&dir) {
      Ok(stamp) => stamp,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
      Err(error) => return Err(crate::path_error(&dir, error)),
    };
    if let Some(paths) = lock(&self.event_read_caches, "event read cache mutex")
      .archive_paths
      .fresh(&dir, stamp.signature)
    {
      return Ok(paths);
    }
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Arc::new(Vec::new())),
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
      stamp,
      Arc::clone(&paths),
    );
    Ok(paths)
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
  request_probe::page_timed(
    |probe| &mut probe.page_history_ms,
    || {
      let Some(map) = open_fact_file(path)? else { return Ok((None, 0)) };
      let mut walk = ReverseFactLines::new(&map, floor, end);
      let value = visit_reverse_fact_lines(&mut walk, types, visit);
      Ok((value, walk.examined()))
    },
  )
}

pub(crate) fn open_fact_file(path: &Path) -> StoreResult<Option<FileBytes>> {
  match fsutil::read_or_map_file(path) {
    Ok(map) => Ok(map),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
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
    let top =
      usize::try_from(end.min(bytes.len() as u64)).expect("a mapped file offset fits in usize");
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
      let newline =
        memchr::memrchr(b'\n', &self.bytes[self.floor..pos]).map(|index| self.floor + index);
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
fn visit_line_facts<T>(
  line: &[u8],
  types: &[&str],
  visit: &mut impl FnMut(ChatEvent) -> Option<T>,
) -> Option<T> {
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

/// Take the physical-line slots `[start, end)` of `lines`, dropping the slots that parsed to nothing and stamping
/// each kept event with its global index.
///
/// `lines[i]` is live line `first_line + i`; `index_base` is the global index of live line 0 (the archive offset).
/// The stamp is `index_base + first_line + start + j` for the j-th kept slot: a blank or malformed line keeps its
/// index and yields no event, so the returned events' `event_index` values are the log's physical line numbers.
pub(crate) fn slice_live_lines_stamped(
  lines: &[Option<Arc<ChatEvent>>],
  first_line: usize,
  start: usize,
  end: usize,
  index_base: usize,
) -> Vec<ChatEvent> {
  lines
    .iter()
    .skip(start)
    .take(end.saturating_sub(start))
    .enumerate()
    .filter_map(|(offset, slot)| {
      slot.as_ref().and_then(|event| {
        let mut event = (**event).clone();
        if !event.is_object() {
          return None;
        }
        event
          .insert(event_types::EVENT_INDEX, Value::from(index_base + first_line + start + offset));
        Some(event)
      })
    })
    .collect()
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
