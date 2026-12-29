//! The store rules for the messages a listener leaves behind when its place moves, leaves for another place, or is
//! removed.
//!
//! A place's waiting messages are the inputs its old session has stored and no round has claimed yet. When the place
//! moves to a new session, each waiting input is copied into that session, and the old session records one
//! `listener_moved` event naming the moved ids and the place's label, scope and kind. The task tree counts those ids as
//! confirmed, so they stop being pending in the old session, and the old session never opens a round for them. A removal
//! or a switch has no new session: the same event names the ids with no destination. The event is written even when no
//! message was waiting, because the page shows each of those moves.
//!
//! A session that a place comes back to still holds its first copy of an input, confirmed by its own `listener_moved`
//! record. A second copy marked `returned_input` makes that input pending there again.
//!
//! A move appends the copies, waits for them to reach the disk, and only then appends the record, so a durable record
//! always has its copies. The caller holds the place's lock over the whole operation and, between the two appends, a
//! [`InputHold`] on the moved ids, so no round claims one of them while it is pending in both sessions. The listener file
//! changes only once the record is on disk.

use charliebot_core::event_types;
use serde_json::{Value, json};

use crate::held_inputs::InputHold;
use crate::{ChatEvent, ControlGuard, Store, StoreError, StoreResult};

/// The place a release leaves the old session: its platform and key, the label and scope the page shows, why it left
/// (one of the `event_types::LISTENER_*` kinds that name a departure), and the session that took it with that session's
/// name.
pub struct ReleasedPlace<'a> {
  pub platform: &'a str,
  pub key: &'a str,
  pub label: &'a str,
  pub scope: &'a str,
  pub kind: &'static str,
  pub to: Option<(&'a str, &'a str)>,
}

impl Store {
  /// Hold the ids of `inputs`, each of which must carry one, back from every round's claim.
  pub fn hold_inputs(&self, inputs: &[Value]) -> StoreResult<InputHold> {
    let ids = inputs
      .iter()
      .map(|input| input.get("id").and_then(Value::as_str).map(str::to_string))
      .collect::<Option<_>>()
      .ok_or_else(|| StoreError::new("a waiting input carries no id"))?;
    Ok(self.held_inputs.hold(ids))
  }

  /// Whether a move holds the input `id` back from a round's claim.
  pub fn input_held(&self, id: &str) -> bool {
    self.held_inputs.contains(id)
  }
}

/// Append to `to` a copy of each input it does not hold. An input that `to` holds is copied again only when it has left
/// that session since, so a retry adds no duplicate and a handled input stays handled.
pub fn copy_waiting_inputs(
  store: &Store,
  guard: &ControlGuard,
  to: &str,
  inputs: &[Value],
) -> StoreResult<Vec<ChatEvent>> {
  let mut copies = Vec::new();
  for input in inputs {
    let id = input.get("id").and_then(Value::as_str).unwrap_or_default();
    let returns = store.stored_event_sync(to, id)?.is_some();
    if returns && !has_left(store, to, id)? {
      continue;
    }
    let mut copy = input.clone();
    let fields =
      copy.as_object_mut().ok_or_else(|| StoreError::new("a waiting input is not an object"))?;
    // The waiting input may itself be a returned copy, which the new session may be seeing for the first time.
    fields.remove(event_types::RETURNED_INPUT);
    if returns {
      fields.insert(event_types::RETURNED_INPUT.to_string(), json!(true));
    }
    copies.push(store.append_chat_event_locked(guard, to, copy)?);
  }
  Ok(copies)
}

/// Append the `listener_moved` record of `place` to `from_session`, which confirms `input_ids` there. The copies of a
/// move must be on disk before this.
pub fn record_release(
  store: &Store,
  guard: &ControlGuard,
  from_session: &str,
  place: &ReleasedPlace<'_>,
  input_ids: &[String],
) -> StoreResult<ChatEvent> {
  let record = json!({
    "type": event_types::LISTENER_MOVED,
    event_types::LISTENER_PLATFORM: place.platform,
    event_types::LISTENER_PLACE: place.key,
    event_types::LISTENER_LABEL: place.label,
    event_types::LISTENER_SCOPE: place.scope,
    event_types::LISTENER_KIND: place.kind,
    event_types::TO_SESSION_ID: place.to.map(|(id, _)| id),
    event_types::LISTENER_TO_SESSION_NAME: place.to.map(|(_, name)| name),
    event_types::INPUT_IDS: input_ids,
  });
  store.append_chat_event_locked(guard, from_session, record)
}

/// Whether the input `id` that `session_id` holds left it by a move and has not come back since.
fn has_left(store: &Store, session_id: &str, id: &str) -> StoreResult<bool> {
  for event in store.load_all_facts(session_id)?.iter().rev() {
    let event = event.to_value();
    if event["type"] == event_types::LISTENER_MOVED
      && event[event_types::INPUT_IDS]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|moved| moved == id))
    {
      return Ok(true);
    }
    if event["id"] == id && event[event_types::RETURNED_INPUT] == true {
      return Ok(false);
    }
  }
  Ok(false)
}
