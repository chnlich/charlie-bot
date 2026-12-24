//! The `listeners` overlay of a session: the places the session listens to, as the sidebar rows, the session detail and
//! the session bootstrap each carry it. Every read builds the list here, so the three answer one value.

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
  json!(file.overlay(name, key, scope_of_key(platform, key)))
}

/// Every place of each session, in platform name then place key order. Each platform's listener files are read once.
fn all_places(hooks: &RuntimeHooks, home: &Path) -> StoreResult<HashMap<String, Vec<Value>>> {
  let mut platforms: Vec<_> = hooks.listener_platforms().collect();
  platforms.sort_by_key(|(name, _)| *name);
  let mut places: HashMap<String, Vec<Value>> = HashMap::new();
  for (name, platform) in platforms {
    for (key, file) in listener_files::list_listeners(home, name)? {
      let overlay = overlay_of(name, platform.as_ref(), &key, &file);
      places.entry(file.session_id).or_default().push(overlay);
    }
  }
  Ok(places)
}

/// The overlay of every session that listens to a place, by session id.
pub(crate) fn listeners_by_session(
  hooks: &RuntimeHooks,
  home: &Path,
) -> StoreResult<HashMap<String, Value>> {
  Ok(
    all_places(hooks, home)?
      .into_iter()
      .map(|(session, places)| (session, Value::Array(places)))
      .collect(),
  )
}

/// The overlay of the places one session listens to, or None when it listens to none.
pub(crate) fn session_listeners(
  hooks: &RuntimeHooks,
  home: &Path,
  session_id: &str,
) -> StoreResult<Option<Value>> {
  Ok(listeners_by_session(hooks, home)?.remove(session_id))
}

/// Adds the `listeners` key to a session object when the session listens to a place. A session that listens to none
/// has no key, as a sidebar row has none.
pub(crate) fn insert_session_listeners(
  object: &mut Map<String, Value>,
  hooks: &RuntimeHooks,
  home: &Path,
  session_id: &str,
) -> StoreResult<()> {
  if let Some(listeners) = session_listeners(hooks, home, session_id)? {
    object.insert(charliebot_store::sidebar_state::LISTENER_FIELD.to_string(), listeners);
  }
  Ok(())
}
