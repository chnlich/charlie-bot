//! The shared event cache's `(events, indices)` pair: each cached event's global index, parallel to the event
//! list, and the stamped reads that hand index-space consumers their `event_index` values back.
//!
//! The index space is the live log's physical lines plus the archive offset: a blank or malformed line takes an
//! index and parses to nothing, so `indices` is parallel to `events` but shorter than the log's line count. The
//! pair is read and written under the session's event-cache lock, so a reader never sees events from one snapshot
//! with indices from another. [`crate::live_load`] fills the cache.

use std::cell::Cell;
use std::future::Future;
use std::panic::Location;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use charliebot_core::event_types;
use charliebot_core::logging::STORE_LOG_TARGET;
use serde_json::Value;

use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::events::{SharedChatEventRange, WHOLE_LOG_LOGGED_BYTES};
use crate::{Store, StoreResult};

/// A session's shared events and each event's global index, parallel to the events.
pub(crate) type IndexedEvents = (Arc<Vec<SharedChatEvent>>, Arc<Vec<usize>>);
impl Store {
  /// [`Self::load_chat_events_shared_sync`] with each event's global index, parallel to the returned list.
  #[track_caller]
  pub(crate) fn load_chat_events_shared_indexed_sync(
    &self,
    session_id: &str,
  ) -> StoreResult<IndexedEvents> {
    let history = self.load_history_until(session_id, &mut || false)?;
    let history = history.expect("a load that no stop request ends returns the history");
    Ok((history.events, history.indices))
  }

  /// [`Self::load_chat_events_shared_sync`] with the index the log's next line takes, read under the same lock so the
  /// pair names one snapshot: `archive_offset` plus the live log's physical line count at that moment.
  #[track_caller]
  pub fn load_chat_events_shared_with_extent_sync(
    &self,
    session_id: &str,
  ) -> StoreResult<(IndexedEvents, usize)> {
    let history = self.load_history_until(session_id, &mut || false)?;
    let history = history.expect("a load that no stop request ends returns the history");
    Ok(((history.events, history.indices), history.next_event_index))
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

  /// Logs a whole-log chat-events load of [`WHOLE_LOG_LOGGED_BYTES`] or more with its file, size,
  /// wall time, the code that asked for the load, and the parsed-log cache's totals as the load
  /// found them, so a slow boot names the log it waited on and the cache's growth shows against
  /// the server's memory. One line per large load. Grepping the event name counts them.
  pub(crate) fn log_whole_log_load(&self, path: &Path, started: Instant, caller: &Location<'_>) {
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
    let history = self.load_history(session_id, caller).await?;
    Ok((history.events, history.indices))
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
