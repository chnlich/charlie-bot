//! Resolve waiting messages to their listener places for transfers and startup recovery.

use std::collections::BTreeMap;
use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::listener::ListenerPlatform;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::{StoreError, StoreResult};
use serde_json::{Value, json};

use crate::dispatch::Dispatcher;

/// One place a session holds, with its platform's hook.
pub struct Held {
  pub platform: &'static str,
  pub hook: Arc<dyn ListenerPlatform>,
  pub key: String,
  pub file: ListenerFile,
}

/// Every place `session_id` holds, on every registered platform.
pub fn held_places(features: &FeatureContext, session_id: &str) -> StoreResult<Vec<Held>> {
  let home =
    features.config.get().map_err(|e| StoreError::new(e.to_string()))?.charliebot_home.clone();
  let mut held = Vec::new();
  for (platform, hook) in features.hooks.listener_platforms() {
    for (key, file) in listener_files::listeners_of_session(&home, platform, session_id)? {
      held.push(Held { platform, hook: Arc::clone(&hook), key, file });
    }
  }
  Ok(held)
}

/// The keys that may name the place of an input's platform `block`, the thread's before its channel's. A listener
/// arrival names its place. A summons names none: its block spells the keys (Feishu), or lacks a field of them and the
/// session's stored origin of that thread spells them (Slack, Discord). A Discord block's channel id may be the thread
/// itself, so only the thread id is compared.
fn place_keys(
  hook: &dyn ListenerPlatform,
  block: &Value,
  session: Option<&SessionMetadata>,
) -> Vec<String> {
  if let Some(key) = block.get(event_types::LISTENER_PLACE).and_then(Value::as_str) {
    return vec![key.to_string()];
  }
  let place = hook.place();
  let keys_of = |origin: &Value| -> Vec<String> {
    [(place.key_of)(origin), (place.channel_key_of)(origin)].into_iter().flatten().collect()
  };
  let keys = keys_of(block);
  if !keys.is_empty() {
    return keys;
  }
  let thread = (place.thread_of)(block);
  session
    .and_then(|meta| meta.extra(hook.origin_field()))
    .filter(|origin| thread.is_some() && (place.thread_of)(origin) == thread)
    .map(keys_of)
    .unwrap_or_default()
}

/// The session's waiting inputs of each held place, by its index in `held`. Each returned input names its place in its
/// platform block, so the session it moves to finds it again without the source's stored origin.
pub fn waiting_by_place(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  session_id: &str,
  held: &[Held],
) -> StoreResult<BTreeMap<usize, Vec<Value>>> {
  let mut by_place: BTreeMap<usize, Vec<Value>> = BTreeMap::new();
  if held.is_empty() {
    return Ok(by_place);
  }
  let session = features.store.get_session_cached_or_read_sync(session_id)?;
  for input in dispatch.all_pending_inputs(session_id)? {
    let mut input = input.to_value();
    let found = held.iter().enumerate().find_map(|(index, place)| {
      let block = input.get(place.platform)?;
      let keys = place_keys(place.hook.as_ref(), block, session.as_deref());
      // The thread's own place is preferred over its channel's.
      let own = keys.iter().find(|key| {
        held.iter().any(|other| other.platform == place.platform && other.key == **key)
      })?;
      (*own == place.key).then_some((index, place))
    });
    if let Some((index, place)) = found {
      input[place.platform][event_types::LISTENER_PLACE] = json!(place.key);
      by_place.entry(index).or_default().push(input);
    }
  }
  Ok(by_place)
}

/// The waiting inputs of the place `key` on `platform` that `session_id` holds.
pub fn waiting_inputs_of_place(
  features: &FeatureContext,
  dispatch: &Dispatcher,
  session_id: &str,
  platform: &str,
  key: &str,
) -> StoreResult<Vec<Value>> {
  let held = held_places(features, session_id)?;
  let index = held.iter().position(|place| place.platform == platform && place.key == key);
  let mut by_place = waiting_by_place(features, dispatch, session_id, &held)?;
  Ok(index.and_then(|index| by_place.remove(&index)).unwrap_or_default())
}
