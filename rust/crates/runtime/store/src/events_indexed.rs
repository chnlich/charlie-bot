//! The shared event cache's `(events, indices)` pair: each cached event's global index, parallel to the event
//! list, and the stamped reads that hand index-space consumers their `event_index` values back.
//!
//! The index space is the live log's physical lines plus the archive offset: a blank or malformed line takes an
//! index and parses to nothing, so `indices` is parallel to `events` but shorter than the log's line count. The
//! pair is read and written under the session's event-cache lock, so a reader never sees events from one snapshot
//! with indices from another.

use charliebot_core::off_worker::off_worker;
use std::cell::Cell;
use std::future::Future;
use std::panic::Location;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use charliebot_core::event_types;
use charliebot_core::logging::STORE_LOG_TARGET;
use serde_json::Value;

use crate::event_types::FileIdentity;
use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::events::{SharedChatEventRange, WHOLE_LOG_LOGGED_BYTES};
use crate::lock::lock;
use crate::ndjson;
use crate::request_probe;
use crate::store::CachedChatEvents;
use crate::{Store, StoreError, StoreResult};

/// A session's shared events and each event's global index, parallel to the events.
pub(crate) type IndexedEvents = (Arc<Vec<SharedChatEvent>>, Arc<Vec<usize>>);
/// The events of one bounded read, each with its physical line index, and the bytes it read; `None` when the read was
/// stopped before it started.
pub(crate) type IndexedChatEvents = Option<(Vec<(usize, ChatEvent)>, usize)>;

impl Store {
  /// [`Self::load_chat_events_shared_sync`] with each event's global index, parallel to the returned list.
  #[track_caller]
  pub(crate) fn load_chat_events_shared_indexed_sync(
    &self,
    session_id: &str,
  ) -> StoreResult<IndexedEvents> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    self.load_chat_events_shared_locked(session_id, &mut cache)
  }

  /// [`Self::load_chat_events_shared_sync`] with the index the log's next line takes, read under the same lock so the
  /// pair names one snapshot: `archive_offset` plus the live log's physical line count at that moment.
  #[track_caller]
  pub fn load_chat_events_shared_with_extent_sync(
    &self,
    session_id: &str,
  ) -> StoreResult<(IndexedEvents, usize)> {
    let cache_entry = self.events_cache_entry(session_id);
    let mut cache = lock(&cache_entry, "session event cache mutex");
    let indexed = self.load_chat_events_shared_locked(session_id, &mut cache)?;
    let extent = cache.as_ref().expect("event cache entry was loaded above").next_event_index;
    Ok((indexed, extent))
  }

  /// [`Self::load_chat_events_range_indexed`] with each `event_index` stamp removed, so the events read as they are
  /// stored. Stored events never carry the stamp: the append path stamps only the copy it returns.
  pub fn load_chat_events_range(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
  ) -> StoreResult<(Vec<ChatEvent>, bool)> {
    let (mut events, has_more) = self.load_chat_events_range_indexed(session_id, start, end)?;
    for event in &mut events {
      event.remove(event_types::EVENT_INDEX);
    }
    Ok((events, has_more))
  }

  /// The archive events at global indices `[start, end)`, stamped with those indices.
  ///
  /// Archive files hold only lines the recycle pass could parse, so a file's parsed positions are its line
  /// numbers and the j-th event of the range sits at index `start + j`.
  pub(crate) fn load_archive_events_stamped(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
  ) -> StoreResult<Vec<ChatEvent>> {
    let events = self.load_archive_range(session_id, start, end)?;
    Ok(
      events
        .iter()
        .enumerate()
        .filter_map(|(offset, event)| {
          let mut event = event.as_ref().clone();
          if !event.is_object() {
            return None;
          }
          event.insert(event_types::EVENT_INDEX, Value::from(start + offset));
          Some(event)
        })
        .collect(),
    )
  }

  /// The shared range's window events with their `event_index` stamps restored, for consumers that project the
  /// window in the global index space. Cached events are stored form, so each window event whose parallel index
  /// is known is cloned once and stamped; a range whose events already carry stamps returns its window's shared
  /// events unchanged.
  pub fn stamped_shared_window(&self, range: &SharedChatEventRange) -> Vec<SharedChatEvent> {
    let events = &range.events[range.range.clone()];
    let Some(indices) = &range.indices else { return events.to_vec() };
    let window_indices = &indices[range.range.clone()];
    events
      .iter()
      .zip(window_indices.iter())
      .map(|(event, index)| {
        if event.get(event_types::EVENT_INDEX).is_some() || !event.is_object() {
          return Arc::clone(event);
        }
        let mut stamped = (**event).clone();
        stamped.insert(event_types::EVENT_INDEX, Value::from(*index));
        Arc::new(stamped)
      })
      .collect()
  }

  #[track_caller]
  pub(crate) fn load_chat_events_shared_locked(
    &self,
    session_id: &str,
    cache: &mut Option<CachedChatEvents>,
  ) -> StoreResult<IndexedEvents> {
    #[cfg(test)]
    self.history_reads.fetch_add(1, Ordering::Relaxed);
    if let Some(cached) = cache.as_ref() {
      return Ok((Arc::clone(&cached.events), Arc::clone(&cached.indices)));
    }
    let archive_offset = self.read_archive_offset(session_id)?;
    let identity = FileIdentity::read(&self.chat_events_path(session_id))?;
    let _mark = self.loading_marks.publish(session_id, identity);
    let (indexed, line_count) = self
      .read_chat_events_file_indexed_until(&self.chat_events_path(session_id), &mut || false)?
      .expect("a read that no stop request ends returns events");
    let (events, indices) = split_indexed_events(indexed, archive_offset);
    let events: Arc<Vec<SharedChatEvent>> = Arc::new(events);
    let indices: Arc<Vec<usize>> = Arc::new(indices);
    *cache = Some(CachedChatEvents {
      generation: self.next_events_cache_generation(),
      identity: Arc::new(()),
      events: Arc::clone(&events),
      indices: Arc::clone(&indices),
      next_event_index: archive_offset + line_count,
    });
    self.cached_events_changed(session_id, events.len());
    Ok((events, indices))
  }

  #[track_caller]
  pub(crate) fn load_chat_events_shared_locked_until(
    &self,
    session_id: &str,
    cache: &mut Option<CachedChatEvents>,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<IndexedEvents>> {
    #[cfg(test)]
    self.history_reads.fetch_add(1, Ordering::Relaxed);
    if let Some(cached) = cache.as_ref() {
      return Ok(Some((Arc::clone(&cached.events), Arc::clone(&cached.indices))));
    }
    let archive_offset = self.read_archive_offset(session_id)?;
    let identity = FileIdentity::read(&self.chat_events_path(session_id))?;
    let _mark = self.loading_marks.publish(session_id, identity);
    let Some((indexed, line_count)) =
      self.read_chat_events_file_indexed_until(&self.chat_events_path(session_id), should_stop)?
    else {
      return Ok(None);
    };
    let (events, indices) = split_indexed_events(indexed, archive_offset);
    let events: Arc<Vec<SharedChatEvent>> = Arc::new(events);
    let indices: Arc<Vec<usize>> = Arc::new(indices);
    *cache = Some(CachedChatEvents {
      generation: self.next_events_cache_generation(),
      identity: Arc::new(()),
      events: Arc::clone(&events),
      indices: Arc::clone(&indices),
      next_event_index: archive_offset + line_count,
    });
    self.cached_events_changed(session_id, events.len());
    Ok(Some((events, indices)))
  }

  /// Read one live event file's parsed events with each event's physical line index and the file's line count,
  /// so the caller can stamp the events with their global indices.
  #[track_caller]
  fn read_chat_events_file_indexed_until(
    &self,
    path: &Path,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<IndexedChatEvents> {
    // Taken here: `#[track_caller]` does not reach into the closure below.
    let caller = Location::caller();
    self.history_work.file_reads.fetch_add(1, Ordering::Relaxed);
    request_probe::note(|probe| probe.history_reads += 1);
    let started = Instant::now();
    let read = off_worker(|| {
      #[cfg(test)]
      if let Some(hook) = lock(&self.event_read_hook, "event read hook mutex").clone() {
        hook();
      }
      ndjson::read_file_compact_sized_until_indexed(path, should_stop)
    });
    self.log_whole_log_load(path, started, caller);
    let (events, bytes) = read?;
    self.history_work.file_read_bytes.fetch_add(bytes, Ordering::Relaxed);
    note_thread_history_bytes(bytes);
    Ok(events)
  }

  /// Logs a whole-log chat-events load of [`WHOLE_LOG_LOGGED_BYTES`] or more with its file, size,
  /// wall time, the code that asked for the load, and the parsed-log cache's totals as the load
  /// found them, so a slow boot names the log it waited on and the cache's growth shows against
  /// the server's memory. One line per large load. Grepping the event name counts them.
  fn log_whole_log_load(&self, path: &Path, started: Instant, caller: &Location<'_>) {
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
        caller = %caller,
        "chat_events_file_read"
      );
    }
  }

  /// Read a live event file into the shared cache from Tokio's blocking pool, with each event's global index.
  #[track_caller]
  pub(crate) fn load_chat_events_shared_async<'a>(
    &'a self,
    session_id: &'a str,
  ) -> impl Future<Output = StoreResult<IndexedEvents>> + Send + 'a {
    // Taken here: `#[track_caller]` does not reach into the future below.
    let caller = Location::caller();
    async move { self.load_chat_events_shared(session_id, caller).await }
  }

  pub(crate) async fn load_chat_events_shared(
    &self,
    session_id: &str,
    caller: &'static Location<'static>,
  ) -> StoreResult<IndexedEvents> {
    let started = Instant::now();
    let cache_entry = self.events_cache_entry(session_id);
    let path = self.chat_events_path(session_id);
    let loaded_path = path.clone();
    let generation = self.next_events_cache_generation.fetch_add(1, Ordering::Relaxed);
    let archive_offset = self.read_archive_offset(session_id)?;
    #[cfg(test)]
    let read_hook = lock(&self.event_read_hook, "event read hook mutex").clone();
    let ledger = Arc::clone(&self.event_cache_ledger);
    let ledger_session = session_id.to_string();
    let marks = Arc::clone(&self.loading_marks);
    let (events, indices, read_bytes) = tokio::task::spawn_blocking(move || {
      let mut cache = lock(&cache_entry, "session event cache mutex");
      if let Some(cached) = cache.as_ref() {
        return Ok::<_, StoreError>((
          Arc::clone(&cached.events),
          Arc::clone(&cached.indices),
          None,
        ));
      }
      let _mark = marks.publish(&ledger_session, FileIdentity::read(&path)?);
      #[cfg(test)]
      if let Some(hook) = read_hook {
        hook();
      }
      request_probe::note(|probe| probe.history_reads += 1);
      let (indexed, bytes) = ndjson::read_file_compact_sized_until_indexed(&path, &mut || false)?;
      let (indexed, line_count) = indexed.expect("a read that no stop request ends returns events");
      let (events, indices) = split_indexed_events(indexed, archive_offset);
      let events: Arc<Vec<SharedChatEvent>> = Arc::new(events);
      let indices: Arc<Vec<usize>> = Arc::new(indices);
      *cache = Some(CachedChatEvents {
        generation,
        identity: Arc::new(()),
        events: Arc::clone(&events),
        indices: Arc::clone(&indices),
        next_event_index: archive_offset + line_count,
      });
      lock(&ledger, "event cache ledger mutex").record(&ledger_session, events.len());
      Ok((events, indices, Some(bytes)))
    })
    .await
    .map_err(|error| StoreError::new(error.to_string()))??;
    if let Some(bytes) = read_bytes {
      self.log_whole_log_load(&loaded_path, started, caller);
      self.history_work.file_reads.fetch_add(1, Ordering::Relaxed);
      self.history_work.file_read_bytes.fetch_add(bytes, Ordering::Relaxed);
      // The entry lock is released here, so the bound may evict other sessions.
      self.keep_event_cache_within_bound(session_id);
    }
    Ok((events, indices))
  }
}

thread_local! {
  static THREAD_HISTORY_BYTES: Cell<u64> = const { Cell::new(0) };
}

/// Add to the history bytes the calling thread has read.
pub(crate) fn note_thread_history_bytes(bytes: u64) {
  THREAD_HISTORY_BYTES.set(THREAD_HISTORY_BYTES.get() + bytes);
}

/// The history bytes the calling thread has read, so a caller measures its own reads and not those of other threads.
/// [`Store::history_work`] counts the whole process.
pub fn thread_history_read_bytes() -> u64 {
  THREAD_HISTORY_BYTES.get()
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
