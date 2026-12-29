//! The live log's current turn, read from the log's end.
//!
//! A reader of the turn that is running needs no event before the last `master_done`, save an input of the running run
//! that waited there, which it looks up by id (`reply_order::running_turn_receipts`). A long session's live log holds
//! hundreds of megabytes, so parsing it whole for a few events costs seconds while the event cache is cold.

use std::sync::Arc;

use charliebot_core::event_types::MASTER_DONE;
use charliebot_core::off_worker::off_worker;

use crate::events::ReverseFactLines;
use crate::file_scan::open_fact_file;
use crate::lock::lock;
use crate::{CompactValue, SharedChatEvent, Store, StoreResult, ndjson};

fn ends_turn(event: &SharedChatEvent) -> bool {
  event.get("type").and_then(CompactValue::as_str) == Some(MASTER_DONE)
}

impl Store {
  /// The live log's events after its last `master_done`, in log order, or the whole live log when it holds none. A
  /// cold cache stays cold: only the lines of the turn and the `master_done` before them are parsed.
  pub fn load_live_turn_sync(&self, session_id: &str) -> StoreResult<Vec<SharedChatEvent>> {
    let cache_entry = self.events_cache_entry(session_id);
    let bytes = {
      // Every append holds this lock, so the bytes taken under it end on a whole line.
      let cache = lock(&cache_entry, "session event cache mutex");
      if let Some(cached) = cache.as_ref() {
        let start = cached.events.iter().rposition(ends_turn).map_or(0, |index| index + 1);
        return Ok(cached.events[start..].to_vec());
      }
      open_fact_file(&self.chat_events_path(session_id))?
    };
    let Some(bytes) = bytes else { return Ok(Vec::new()) };
    off_worker(|| {
      let mut lines = ReverseFactLines::new(&bytes, 0, bytes.len() as u64);
      let mut turn = Vec::new();
      while let Some(line) = lines.next_line() {
        let Some(event) = ndjson::parse_line_compact(line).map(Arc::new) else { continue };
        if ends_turn(&event) {
          break;
        }
        turn.push(event);
      }
      turn.reverse();
      Ok(turn)
    })
  }
}

#[cfg(test)]
#[path = "live_turn_tests.rs"]
mod tests;
