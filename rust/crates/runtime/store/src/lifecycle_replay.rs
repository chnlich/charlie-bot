//! The replayed lifecycle facts that the fold applies.
//!
//! A lifecycle fact whose id repeats an earlier event's id is normally a repeat that the fold skips. A replayed
//! lifecycle fact repeats the id of the fact it replays, and the fold applies it as that fact, the way the tail read of
//! the newest lifecycle fact does. Only a repeat of a lifecycle fact by a lifecycle fact counts: a fact that shares an
//! id with a note or any other event stays skipped.

use charliebot_core::event_types;

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::task_tree_state::EventIdIndex;

/// The lifecycle facts that set a node's task state: the walk stops at the newest of these.
pub(crate) const LIFECYCLE_STATE_TYPES: &[&str] =
  &[event_types::CLONE_START, event_types::TASK_CLOSED, event_types::TASK_REOPENED];

/// Whether the event is a fact that sets the node's task state.
fn sets_task_state(event: &ChatEvent) -> bool {
  event
    .get("type")
    .and_then(CompactValue::as_str)
    .is_some_and(|kind| LIFECYCLE_STATE_TYPES.contains(&kind))
}

/// Whether a repeated id is a replayed lifecycle fact whose id repeats an earlier lifecycle fact's id. The fold
/// applies such a fact as the state it sets. Any other repeated id is skipped.
pub(crate) fn replays_lifecycle_fact(index: &EventIdIndex, event: &ChatEvent) -> bool {
  sets_task_state(event)
    && event
      .get("id")
      .and_then(CompactValue::as_str)
      .and_then(|id| index.find_event(id))
      .is_some_and(|first| sets_task_state(&first))
}
