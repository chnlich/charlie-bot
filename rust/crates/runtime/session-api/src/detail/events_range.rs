//! The page read of the chat log's history, called by the events route's page. The read imports nothing from `detail`,
//! so a module of `detail` can import it.

use charliebot_store::{Store, StoreResult};
use serde_json::Value;

/// One page of the history that ends at or before `before`: its messages, the absolute index of its first event (the
/// next older page's `before`), and whether older events remain. `live_events` is the live log's event count, which the
/// caller reads once for a walk of pages.
pub(super) fn events_range_messages(
  store: &Store,
  session_id: &str,
  archive_offset: usize,
  live_events: usize,
  before: usize,
  limit: usize,
) -> StoreResult<(Vec<Value>, usize, bool)> {
  let end = before.min(archive_offset + live_events);
  let start = store.receipt_safe_window_start(session_id, end.saturating_sub(limit), end)?;
  let (events, has_more) = store.load_chat_events_range_indexed(session_id, start, end)?;
  let messages = store.events_to_messages_at(&events, start)?;
  Ok((messages, start, has_more))
}
