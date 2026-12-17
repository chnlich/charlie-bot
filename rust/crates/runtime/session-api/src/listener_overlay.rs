//! The `listener` overlay of a session: the place the session listens to, as the sidebar rows, the session detail and
//! the session bootstrap each carry it. Every read builds the object here, so the three answer one value.

use std::collections::HashMap;
use std::path::Path;

use charliebot_services::RuntimeHooks;
use charliebot_services::listener::{ListenerPlatform, scope_of_key};
use charliebot_store::StoreResult;
use charliebot_store::listener_files::{self, ListenerFile};
use serde_json::{Map, Value, json};

/// The overlay object of one listener file on the platform `name`. The platform's key reader names the scope.
fn overlay_of(
  name: &str,
  platform: &dyn ListenerPlatform,
  key: &str,
  file: &ListenerFile,
) -> Value {
  json!(file.overlay(name, scope_of_key(platform, key)))
}

/// The overlay of every session that listens to a place, by session id. Each platform's listener files are read once.
pub(crate) fn listeners_by_session(
  hooks: &RuntimeHooks,
  home: &Path,
) -> StoreResult<HashMap<String, Value>> {
  let mut listeners = HashMap::new();
  for (name, platform) in hooks.listener_platforms() {
    for (key, file) in listener_files::list_listeners(home, name)? {
      listeners.insert(file.session_id.clone(), overlay_of(name, platform.as_ref(), &key, &file));
    }
  }
  Ok(listeners)
}

/// The overlay of the place one session listens to, or None when it listens to none.
pub(crate) fn session_listener(
  hooks: &RuntimeHooks,
  home: &Path,
  session_id: &str,
) -> StoreResult<Option<Value>> {
  for (name, platform) in hooks.listener_platforms() {
    if let Some((key, file)) = listener_files::listener_of_session(home, name, session_id)? {
      return Ok(Some(overlay_of(name, platform.as_ref(), &key, &file)));
    }
  }
  Ok(None)
}

/// Adds the `listener` key to a session object when the session listens to a place. A session that listens to none
/// has no key, as a sidebar row has none.
pub(crate) fn insert_session_listener(
  object: &mut Map<String, Value>,
  hooks: &RuntimeHooks,
  home: &Path,
  session_id: &str,
) -> StoreResult<()> {
  if let Some(listener) = session_listener(hooks, home, session_id)? {
    object.insert(charliebot_store::sidebar_state::LISTENER_FIELD.to_string(), listener);
  }
  Ok(())
}
