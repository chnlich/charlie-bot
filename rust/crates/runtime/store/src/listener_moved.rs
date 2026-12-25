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
//! The caller holds the store's control guard for the whole transfer, so a message that arrives during a move lands in
//! one session only.
//!
//! The two sessions' logs are separate files, so the copies are on disk before the record that confirms the inputs is
//! written. A failed copy or a crash leaves the inputs pending in the old session.

use charliebot_core::event_types;
use serde_json::{Value, json};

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

/// Move the waiting inputs of `from_session` on one place to the session `place.to` names, or drop them when no session
/// takes the place.
///
/// Returns the events appended, the `listener_moved` record first, then each copied input in the new session. An input
/// the new session already holds is not copied again, so a retry adds no duplicate.
pub async fn release_waiting_inputs(
  store: &Store,
  guard: &ControlGuard,
  from_session: &str,
  place: &ReleasedPlace<'_>,
  inputs: &[Value],
) -> StoreResult<Vec<ChatEvent>> {
  let input_ids: Vec<String> = inputs
    .iter()
    .map(|input| input.get("id").and_then(Value::as_str).map(str::to_string))
    .collect::<Option<_>>()
    .ok_or_else(|| StoreError::new("a waiting input carries no id"))?;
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
  let mut copies = Vec::with_capacity(inputs.len());
  if let Some((to, _)) = place.to {
    for input in inputs {
      let id = input.get("id").and_then(Value::as_str).unwrap_or_default();
      if store.stored_event_sync(to, id)?.is_some() {
        continue;
      }
      copies.push(store.append_chat_event_locked(guard, to, input.clone())?);
    }
    guard.wait_appends_durable(&store.chat_events_path(to)).await?;
  }
  let mut appended = vec![store.append_chat_event_locked(guard, from_session, record)?];
  appended.append(&mut copies);
  Ok(appended)
}
