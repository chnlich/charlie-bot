//! The window a socket catch-up replays instead of the whole live log, when the log is not cached.
//!
//! A catch-up sends the frames of the events at and after the page's cursor, and the aggregator needs the events
//! before the cursor only for the state they leave. A `master_done` closes the open draft, its tool rows and the open
//! turn. A held user message expires at the second turn end after its arrival, and the aggregator keeps that many ended
//! run ids. The last committed message with assistant text outlives turns. So a replay that starts right after a
//! `master_done`, with two more `master_done`s and a new assistant text committed before the cursor,
//! reaches the cursor in the state that a replay of the whole log reaches it in.

use std::panic::Location;
use std::sync::Arc;

use crate::aggregator::parent_tool_use_id;
use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::run_text::assistant_row_text;
use crate::{Store, StoreResult};
use charliebot_core::continued_text::continues_text;
use charliebot_core::event_types::{self, EventFields, is_truthy};

const ENABLE_REPLAY_WINDOW: bool = true;
/// The events below the cursor that the first read covers. Each further read covers four times as many.
const FIRST_SPAN: usize = 512;
/// A window that would start further below the cursor than this is not looked for.
const MAX_SPAN: usize = FIRST_SPAN * 256;
/// The turn ends between the window's start and the cursor, `input_receipts`' two.
const TURN_ENDS_BEFORE_CURSOR: usize = 2;

/// The events of a window and each one's global index, parallel to the events.
pub type ReplayWindow = (Vec<SharedChatEvent>, Vec<usize>);

impl Store {
  /// Read the session's live log into the event cache on a background task.
  #[track_caller]
  pub fn cache_chat_events_in_background(self: &Arc<Self>, session_id: &str) {
    // Taken here: `#[track_caller]` does not reach into the task below.
    let caller = Location::caller();
    let store = Arc::clone(self);
    let session_id = session_id.to_string();
    tokio::spawn(async move {
      if let Err(error) = store.load_chat_events_shared(&session_id, caller).await {
        tracing::error!(session = %session_id, error = %error, "background event cache load failed");
      }
    });
  }

  /// The events from a turn boundary below `cursor` to the log's end at `count`, or `None` when the caller replays the
  /// cached log: the log is cached, or no boundary lies within [`MAX_SPAN`] events of the cursor in the live log.
  pub fn cold_replay_window(
    &self,
    session_id: &str,
    cursor: usize,
    count: usize,
  ) -> StoreResult<Option<ReplayWindow>> {
    if !ENABLE_REPLAY_WINDOW || self.holds_cached_history(session_id) {
      return Ok(None);
    }
    // A replay of the cached log starts at the live log's first line, so a window never reads the archive.
    let floor = self.read_archive_offset(session_id)?;
    if cursor <= floor {
      return Ok(None);
    }
    let mut span = FIRST_SPAN;
    while span <= MAX_SPAN {
      let start = cursor.saturating_sub(span).max(floor);
      let (mut events, _) = self.load_chat_events_range_indexed(session_id, start, count)?;
      if let Some(first) = window_start(&events, cursor)? {
        let mut indices = Vec::with_capacity(events.len() - first);
        let events = events
          .drain(first..)
          .map(|mut event| {
            // The cached events are stored form, so the frames that pass a payload through carry no stamp.
            let index = event_index(&event);
            event.remove(event_types::EVENT_INDEX);
            indices.push(index);
            Arc::new(event)
          })
          .collect();
        return Ok(Some((events, indices)));
      }
      if start == floor {
        break;
      }
      span *= 4;
    }
    Ok(None)
  }
}

fn event_index(event: &ChatEvent) -> usize {
  event
    .field(event_types::EVENT_INDEX)
    .and_then(EventFields::as_u64_field)
    .expect("a range read stamps each event with its index") as usize
}

/// The position in `events` of the first event of the latest window that serves `cursor`.
fn window_start(events: &[ChatEvent], cursor: usize) -> StoreResult<Option<usize>> {
  let mut turn_ends = 0;
  let mut has_text = false;
  let mut plan_after = false;
  let below = events.partition_point(|event| event_index(event) < cursor);
  for (position, event) in events[..below].iter().enumerate().rev() {
    if event.field(event_types::RETURNED_INPUT).is_some_and(is_truthy) {
      continue;
    }
    match event.field("type").and_then(EventFields::as_str_field) {
      Some(event_types::MASTER_DONE) => {
        if turn_ends >= TURN_ENDS_BEFORE_CURSOR && has_text {
          return Ok(Some(position + 1));
        }
        turn_ends += 1;
        plan_after = false;
      }
      // A subagent's text stays out of the turn's draft.
      Some(event_types::ASSISTANT) if turn_ends > 0 && !has_text => {
        if plan_after || parent_tool_use_id(event)?.is_some() {
          continue;
        }
        // A continuation can update a message before the window. ExitPlanMode can consume
        // earlier draft text as a plan without committing a new assistant message.
        has_text = !continues_text(event) && assistant_row_text(event)?.is_some();
        plan_after = event
          .field("message")
          .and_then(|message| message.field("content"))
          .and_then(EventFields::array_items)
          .is_some_and(|blocks| {
            blocks.iter().any(|block| {
              block.field("name").and_then(EventFields::as_str_field) == Some("ExitPlanMode")
            })
          });
      }
      _ => {}
    }
  }
  Ok(None)
}
