//! A session's facts since its context window began, read newest first, so that a long log costs only the bytes back to
//! the window's start, and a later read of the same window only the bytes it gained.

use std::any::{Any, TypeId};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use charliebot_core::off_worker::off_worker;
use memchr::memmem::Finder;

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::events::{ReverseFactLines, visit_line_facts};
use crate::{Store, StoreResult, ndjson, path_error, request_probe, run_logs};

/// One backward read of a session's window.
pub struct WindowRead {
  /// The events whose type the caller asked for, in log order: the ones after where the walk stopped, and the boundary
  /// it stopped at.
  pub events: Vec<ChatEvent>,
  /// The walk found a window start.
  pub from_window_start: bool,
  /// The walk stopped at `since`, so `events` holds only what the log gained after an earlier read.
  pub reached_since: bool,
  /// The id of the newest event that has one, the `since` of the next read.
  pub newest: Option<String>,
}

impl Store {
  /// The events whose type is in `types` from the current context window's start to the log's end.
  ///
  /// The log's append order decides the window: it starts at `first_input`, the id of the first input of the run that
  /// began the model's current conversation. Events before that place belong to an earlier window and events after it to
  /// this one, whatever their timestamps say or lack. The walk goes newest first and stops there, or at a newer event
  /// that `starts_window` accepts (included). Without either it goes on to the beginning. It also stops at the event
  /// `since`, the newest one an earlier read of this window saw, so a read costs what the log gained.
  pub fn load_window_facts_sync(
    &self,
    session_id: &str,
    types: &[&str],
    first_input: Option<&str>,
    since: Option<&str>,
    mut starts_window: impl FnMut(&ChatEvent) -> bool,
  ) -> StoreResult<WindowRead> {
    request_probe::note(|probe| probe.history_reads += 1);
    let first_input = first_input.map(|id| (Finder::new(id.as_bytes()), id));
    let since = since.map(|id| (Finder::new(id.as_bytes()), id));
    let holds = |line: &[u8], mark: &Option<(Finder<'_>, &str)>| {
      mark.as_ref().is_some_and(|(finder, id)| finder.find(line).is_some() && is_event(line, id))
    };
    let mut read = WindowRead {
      events: Vec::new(),
      from_window_start: false,
      reached_since: false,
      newest: None,
    };
    let mut walked_bytes = 0;
    let mut walk = |path: &Path| -> StoreResult<ControlFlow<()>> {
      let Some(map) = run_logs::read_bytes(path).map_err(|error| path_error(path, error))? else {
        return Ok(ControlFlow::Continue(()));
      };
      let mut lines = ReverseFactLines::new(&map, 0, u64::MAX);
      while let Some(line) = lines.next_line() {
        walked_bytes += line.len() as u64 + 1;
        if read.newest.is_none() {
          read.newest = event_id(line);
        }
        if let Some(event) = visit_line_facts(line, types, &mut Some) {
          let start = starts_window(&event);
          read.events.push(event);
          if start {
            read.from_window_start = true;
            return Ok(ControlFlow::Break(()));
          }
        }
        if holds(line, &since) {
          read.reached_since = true;
          return Ok(ControlFlow::Break(()));
        }
        if holds(line, &first_input) {
          read.from_window_start = true;
          return Ok(ControlFlow::Break(()));
        }
      }
      Ok(ControlFlow::Continue(()))
    };
    off_worker(|| -> StoreResult<()> {
      // The live log comes first: a recycle after it is mapped leaves a second copy in an archive, and loses nothing.
      if walk(&self.chat_events_path(session_id))?.is_break() {
        return Ok(());
      }
      for path in self.archive_paths(session_id)?.iter().rev() {
        if walk(path)?.is_break() {
          break;
        }
      }
      Ok(())
    })?;
    self.window_read_bytes.fetch_add(walked_bytes, Ordering::Relaxed);
    read.events.reverse();
    Ok(read)
  }

  /// The log bytes that window reads have walked since the store opened.
  pub fn window_read_bytes(&self) -> u64 {
    self.window_read_bytes.load(Ordering::Relaxed)
  }

  /// The session's one `T` that a feature keeps in memory, made on first use. It goes when the session is deleted or
  /// archived, and with the process.
  pub fn session_slot<T: Any + Default + Send + Sync>(&self, session_id: &str) -> Arc<T> {
    let mut slots = self.session_slots.lock().expect("session slot mutex is not poisoned");
    let slot = slots
      .entry((session_id.to_string(), TypeId::of::<T>()))
      .or_insert_with(|| Arc::new(T::default()));
    Arc::clone(slot).downcast::<T>().expect("a slot holds the type its key names")
  }

  pub(crate) fn drop_session_slots(&self, session_id: &str) {
    let mut slots = self.session_slots.lock().expect("session slot mutex is not poisoned");
    slots.retain(|(id, _), _| id != session_id);
  }
}

fn event_id(line: &[u8]) -> Option<String> {
  let event = ndjson::parse_line_compact(line)?;
  event.get("id").and_then(CompactValue::as_str).map(str::to_string)
}

/// Whether `line` is the event `id` itself. A line that only names the id, such as a delivery record, is not.
fn is_event(line: &[u8], id: &str) -> bool {
  event_id(line).is_some_and(|found| found == id)
}

#[cfg(test)]
#[path = "history_since_tests.rs"]
mod tests;
