//! A session's facts since its context window began, read newest first, so that a long log costs only the bytes back to
//! the window's start.

use std::ops::ControlFlow;
use std::path::Path;

use charliebot_core::off_worker::off_worker;
use memchr::memmem::Finder;

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::events::{ReverseFactLines, visit_line_facts};
use crate::{Store, StoreResult, ndjson, path_error, request_probe, run_logs};

impl Store {
  /// The events whose type is in `types` from the current context window's start to the log's end, in log order, and
  /// whether the walk found a window start.
  ///
  /// The log's append order decides the window: it starts at `first_input`, the id of the first input of the run that
  /// began the model's current conversation. Events before that place belong to an earlier window and events after it to
  /// this one, whatever their timestamps say or lack. The walk goes newest first and stops there, or at a newer event
  /// that `starts_window` accepts (included). Without either it goes on to the beginning.
  pub fn load_window_facts_sync(
    &self,
    session_id: &str,
    types: &[&str],
    first_input: Option<&str>,
    mut starts_window: impl FnMut(&ChatEvent) -> bool,
  ) -> StoreResult<(Vec<ChatEvent>, bool)> {
    request_probe::note(|probe| probe.history_reads += 1);
    let finder = first_input.map(|id| (Finder::new(id.as_bytes()), id));
    let mut events = Vec::new();
    let mut walk = |path: &Path| -> StoreResult<ControlFlow<()>> {
      let Some(map) = run_logs::read_bytes(path).map_err(|error| path_error(path, error))? else {
        return Ok(ControlFlow::Continue(()));
      };
      let mut lines = ReverseFactLines::new(&map, 0, u64::MAX);
      while let Some(line) = lines.next_line() {
        if let Some(event) = visit_line_facts(line, types, &mut Some) {
          let start = starts_window(&event);
          events.push(event);
          if start {
            return Ok(ControlFlow::Break(()));
          }
        }
        if finder
          .as_ref()
          .is_some_and(|(finder, id)| finder.find(line).is_some() && is_event(line, id))
        {
          return Ok(ControlFlow::Break(()));
        }
      }
      Ok(ControlFlow::Continue(()))
    };
    let stopped = off_worker(|| -> StoreResult<bool> {
      // The live log comes first: a recycle after it is mapped leaves a second copy in an archive, and loses nothing.
      if walk(&self.chat_events_path(session_id))?.is_break() {
        return Ok(true);
      }
      for path in self.archive_paths(session_id)?.iter().rev() {
        if walk(path)?.is_break() {
          return Ok(true);
        }
      }
      Ok(false)
    })?;
    events.reverse();
    Ok((events, stopped))
  }
}

/// Whether `line` is the event `id` itself. A line that only names the id, such as a delivery record, is not.
fn is_event(line: &[u8], id: &str) -> bool {
  ndjson::parse_line_compact(line)
    .is_some_and(|event| event.get("id").and_then(CompactValue::as_str) == Some(id))
}

#[cfg(test)]
#[path = "history_since_tests.rs"]
mod tests;
