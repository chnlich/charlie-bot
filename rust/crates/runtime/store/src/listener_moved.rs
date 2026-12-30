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
//! changes only once the record is on disk ([`repoint`]). A server death in between leaves the move cut, and the next
//! start finishes it (`charliebot_tasks::recovery`).

use std::sync::Arc;

use charliebot_core::event_types;
use serde_json::{Value, json};

use crate::held_inputs::InputHold;
use crate::listener_files::{self, ListenerFile};
use crate::{ChatEvent, ControlGuard, Store, StoreError, StoreResult, live_append};

/// A place on its way out of the session its listener file names: what its `listener_moved` record says, and what the
/// file becomes.
pub struct Departure {
  pub platform: String,
  pub key: String,
  /// The file as the transfer found it.
  pub file: ListenerFile,
  pub label: String,
  pub scope: String,
  /// The departure the record names (one of the `event_types::LISTENER_*` kinds).
  pub kind: &'static str,
  /// The session that takes the place, with its name; `None` removes the file.
  pub to: Option<(String, String)>,
  /// The waiting inputs that leave with the place, held back from every claim until this drops.
  pub inputs: InputHold,
}

impl Departure {
  /// Append the departure's `listener_moved` record to the session the file names, which confirms `input_ids` there.
  /// The copies of a move must be on disk before this.
  pub fn record(
    &self,
    store: &Store,
    guard: &ControlGuard,
    input_ids: &[String],
  ) -> StoreResult<ChatEvent> {
    let record = json!({
      "type": event_types::LISTENER_MOVED,
      event_types::LISTENER_PLATFORM: self.platform,
      event_types::LISTENER_PLACE: self.key,
      event_types::LISTENER_LABEL: self.label,
      event_types::LISTENER_SCOPE: self.scope,
      event_types::LISTENER_KIND: self.kind,
      event_types::TO_SESSION_ID: self.to.as_ref().map(|(id, _)| id),
      event_types::LISTENER_TO_SESSION_NAME: self.to.as_ref().map(|(_, name)| name),
      event_types::INPUT_IDS: input_ids,
    });
    store.append_chat_event_locked(guard, &self.file.session_id, record)
  }
}

/// Change the listener file of each departure whose record is on disk, and record its arrival in the session that
/// takes the place. The caller holds the places' locks and no control guard.
pub async fn repoint(store: &Arc<Store>, departures: &[&Departure]) -> StoreResult<()> {
  let home = &store.config().charliebot_home;
  // The first build reads the whole log, so it runs before the lock.
  for (to, _) in departures.iter().filter_map(|departure| departure.to.as_ref()) {
    store.prime_aggregator(to).await?;
  }
  let guard = store.control_lock().await;
  let mut arrivals = Vec::new();
  for departure in departures {
    let (platform, key) = (&departure.platform, &departure.key);
    let Some((to, _)) = &departure.to else {
      listener_files::remove_listener(home, platform, key, &guard)?;
      continue;
    };
    let from = &departure.file.session_id;
    let file = ListenerFile {
      session_id: to.clone(),
      label: departure.label.clone(),
      read_points: departure.file.read_points.clone(),
    };
    listener_files::write_listener(home, platform, key, &file, &guard)?;
    let arrival = json!({
      "type": event_types::SYSTEM,
      "subtype": event_types::LISTENER_SUBTYPE,
      event_types::LISTENER_KIND: event_types::LISTENER_MOVED_HERE,
      event_types::LISTENER_LABEL: departure.label,
      event_types::LISTENER_SCOPE: departure.scope,
      event_types::LISTENER_COUNT: departure.inputs.ids.len(),
      event_types::FROM_SESSION_ID: from,
      event_types::LISTENER_FROM_SESSION_NAME: store.session_name(from).await?,
    });
    let epoch = store.live_aggregator_epoch(to);
    let event = store.append_chat_event_locked(&guard, to, arrival)?;
    arrivals.push((to.clone(), event, epoch));
  }
  guard.release().await?;
  for (session_id, event, epoch) in arrivals {
    live_append::announce_without_cold_build(store, &session_id, &event, epoch).await?;
  }
  Ok(())
}

impl Store {
  /// The session's name, empty when it has no metadata.
  pub async fn session_name(&self, session_id: &str) -> StoreResult<String> {
    Ok(self.get_session(session_id).await?.map(|meta| meta.name).unwrap_or_default())
  }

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
