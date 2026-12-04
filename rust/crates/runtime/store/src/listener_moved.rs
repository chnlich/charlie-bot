//! The store rules for the messages a listener leaves behind when its place moves or is removed.
//!
//! A place's waiting messages are the inputs its old session has stored and no round has claimed yet. When the place
//! moves to a new session, each waiting input is copied into that session, and the old session records one
//! `listener_moved` event naming the moved ids. The task tree counts those ids as confirmed, so they stop being
//! pending in the old session, and the old session never opens a round for them. A removal has no new session: the
//! same event names the ids with no destination.
//!
//! The caller holds the store's control guard for the whole transfer, so a message that arrives during a move lands in
//! one session only.

use charliebot_core::event_types;
use serde_json::{Value, json};

use crate::{CompactValue, ControlGuard, Store, StoreResult};

/// Move the waiting inputs of `from_session` on one place to `to_session`, or drop them when `to_session` is None.
///
/// Returns the events appended, the `listener_moved` record first, then each copied input in the new session. An empty
/// `inputs` appends nothing. An input the new session already holds is not copied again, so a retry adds no duplicate.
pub async fn release_waiting_inputs(
  store: &Store,
  _guard: &ControlGuard,
  from_session: &str,
  platform: &str,
  place_key: &str,
  to_session: Option<&str>,
  inputs: &[Value],
) -> StoreResult<Vec<crate::ChatEvent>> {
  if inputs.is_empty() {
    return Ok(Vec::new());
  }
  let input_ids: Vec<String> = inputs
    .iter()
    .map(|input| input.get("id").and_then(Value::as_str).map(str::to_string))
    .collect::<Option<_>>()
    .ok_or_else(|| crate::StoreError::new("a waiting input carries no id"))?;
  let mut appended = Vec::with_capacity(inputs.len() + 1);
  let record = json!({
    "type": event_types::LISTENER_MOVED,
    event_types::LISTENER_PLATFORM: platform,
    event_types::LISTENER_PLACE: place_key,
    event_types::TO_SESSION_ID: to_session,
    event_types::INPUT_IDS: input_ids,
  });
  appended.push(store.append_chat_event(from_session, record).await?);
  if let Some(to) = to_session {
    let held: std::collections::HashSet<String> = store
      .load_all_facts_view_sync(to)?
      .iter()
      .filter_map(|event| event.get("id").and_then(CompactValue::as_str).map(str::to_string))
      .collect();
    for input in inputs {
      let id = input.get("id").and_then(Value::as_str).unwrap_or_default();
      if held.contains(id) {
        continue;
      }
      appended.push(store.append_chat_event(to, input.clone()).await?);
    }
  }
  Ok(appended)
}
