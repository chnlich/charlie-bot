//! Deferred delivery: an input admitted without a wake, behind `charliebot session send --no-wake`.
//!
//! A deferred input is an ordinary durable input event that also carries `no_wake: true` (`event_types::NO_WAKE`). It
//! never starts a turn. `Dispatcher::pending_inputs` leaves it out, so `dispatch_pending`, the boot recovery sweep and
//! every unfinished-work blocker read the session as if the input were not there. The next turn that starts for any
//! other reason claims it with the turn's other inputs (`Dispatcher::all_pending_inputs` feeds the claim), and the
//! prompt marks it (`delivery_note`). The mark is on the stored event, so a restart changes nothing.
//!
//! A deferred input does not keep its session open. When the session closes first, no turn reads the input; the event
//! stays in the closed session's event log.
//!
//! A child report of a close that the user's own action wrote is deferred too (`close_report_is_deferred`). The parent
//! reads it at its next turn, and `Dispatcher::wake_parent` starts no turn for it.

use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_USER};
use charliebot_store::{ChatEvent, StoreError, StoreResult};
use serde_json::{Map, Value, json};

/// Mark the fields of an input about to be admitted as deferred: the admitted event then carries the no-wake key and
/// starts no turn. The caller admits it with `Dispatcher::admit_input` and calls no dispatch.
pub fn mark_deferred(fields: &mut Value) -> StoreResult<()> {
  let object = fields
    .as_object_mut()
    .ok_or_else(|| StoreError::invalid("task input fields must be an object"))?;
  object.insert("fields".to_string(), json!({ (event_types::NO_WAKE): true }));
  Ok(())
}

/// Whether the extra fields of an input about to be admitted carry the mark that `mark_deferred` writes.
pub fn fields_mark_deferred(extra_fields: &Map<String, Value>) -> bool {
  extra_fields.get(event_types::NO_WAKE).and_then(Value::as_bool) == Some(true)
}

/// The payload entry that marks a control fact deferred, the same key `mark_deferred` sets on an admitted input.
pub fn deferred_field() -> (String, Value) {
  (event_types::NO_WAKE.to_string(), json!(true))
}

/// Whether the parent report of `close` is deferred. The user's own action (archive or cancel from the UI) writes a
/// close whose actor is the user, so its report waits for the parent's next turn. A close that an agent, the server or
/// a sequence writes keeps its wake.
pub fn close_report_is_deferred(close: &ChatEvent) -> bool {
  close.get(ACTOR_FIELD).and_then(CompactValue::as_str) == Some(ACTOR_USER)
}

/// Whether the input was admitted deferred.
pub fn is_deferred(event: &ChatEvent) -> bool {
  event.get(event_types::NO_WAKE).and_then(CompactValue::as_bool) == Some(true)
}

/// The inputs of `pending` that ask for a turn: all but the deferred ones, in order.
pub fn waking(mut pending: Vec<ChatEvent>) -> Vec<ChatEvent> {
  pending.retain(|event| !is_deferred(event));
  pending
}

/// The words the prompt adds to a deferred message's header: that it was sent without a wake, and when.
pub fn delivery_note(event: &ChatEvent) -> Option<String> {
  if !is_deferred(event) {
    return None;
  }
  let sent = event.get("timestamp").and_then(CompactValue::as_str).unwrap_or("an unknown time");
  Some(format!("sent --no-wake at {sent}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn message(no_wake: Option<Value>) -> ChatEvent {
    let mut event = json!({"id": "m1", "type": "agent_message", "content": "note", "timestamp": "2026-01-01T00:00:00Z"});
    if let Some(no_wake) = no_wake {
      event[event_types::NO_WAKE] = no_wake;
    }
    ChatEvent::from(event)
  }

  #[test]
  fn waking_keeps_the_order_and_drops_only_deferred_inputs() {
    let (deferred, plain, unset) =
      (message(Some(json!(true))), message(None), message(Some(json!(false))));
    assert_eq!(waking(vec![plain.clone(), deferred, unset.clone()]), vec![plain, unset]);
  }

  #[test]
  fn the_note_names_the_send_time_of_a_deferred_message_only() {
    let note = delivery_note(&message(Some(json!(true))));
    assert_eq!(note.as_deref(), Some("sent --no-wake at 2026-01-01T00:00:00Z"));
    assert_eq!(delivery_note(&message(None)), None);
  }
}
