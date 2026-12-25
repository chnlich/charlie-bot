//! Moving a listened chat place from one session to another: the one owner of the transfer's steps, which an attach
//! with `move` and an elone share.
//!
//! A move runs under the store's control guard, which also covers the arrival of a message, so a message lands in one
//! session only. The place's waiting messages are copied into the new session and stop being pending in the old one,
//! the listener file changes the session it names and keeps its label and read points, and each session records its
//! side. The wakes are cancelled and armed after the guard is released, since the trigger manager takes its own locks.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Display;
use std::sync::{Arc, Mutex};

use charliebot_core::event_types;
use charliebot_services::listener::{FOLLOW_QUIET_SECONDS, ListenerPlatform, scope_of_key};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::listener_moved::{self, ReleasedPlace};
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::session_fork::ElonePlaces;
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use charliebot_store::{ControlGuard, StoreError, StoreHookFuture, StoreResult};
use serde_json::{Value, json};

use crate::Handles;

/// One place to move: its platform and listener file, and the session that takes it.
pub struct PlaceMove<'a> {
  pub platform: &'a str,
  pub key: &'a str,
  /// The label the file takes and both sessions' records show.
  pub label: &'a str,
  pub scope: &'a str,
  /// The listener file the place holds now, naming the session it moves from.
  pub file: &'a ListenerFile,
  pub to: &'a str,
}

/// Move one place under the control guard, with its `waiting` inputs. The place keeps its read points.
pub async fn move_place_locked(
  handles: &Handles,
  guard: &ControlGuard,
  place: &PlaceMove<'_>,
  waiting: &[Value],
) -> StoreResult<()> {
  let store = &handles.features.store;
  let from = place.file.session_id.as_str();
  let name_of = |meta: Option<SessionMetadata>| meta.map(|meta| meta.name).unwrap_or_default();
  let from_name = name_of(store.get_session(from).await?);
  let to_name = name_of(store.get_session(place.to).await?);
  let from_epoch = store.prime_aggregator(from).await?;
  let to_epoch = store.prime_aggregator(place.to).await?;
  let released = ReleasedPlace {
    platform: place.platform,
    key: place.key,
    label: place.label,
    scope: place.scope,
    kind: event_types::LISTENER_MOVED_AWAY,
    to: Some((place.to, to_name.as_str())),
  };
  let appended =
    listener_moved::release_waiting_inputs(store, guard, from, &released, waiting).await?;
  let mut events = appended.iter();
  if let Some(record) = events.next() {
    store.announce_appended_event(from, record, from_epoch).await?;
  }
  for input in events {
    store.announce_appended_event(place.to, input, to_epoch).await?;
  }
  let file = ListenerFile {
    session_id: place.to.to_string(),
    label: place.label.to_string(),
    read_points: place.file.read_points.clone(),
  };
  let home = handles.features.config.get().map_err(store_error)?.charliebot_home.clone();
  // The file names the new session only once the listener_moved record is durable: a rolled-back record would leave
  // the inputs pending in a session that no longer holds the place. The copies were durable before the record.
  guard.wait_appends_durable(&store.chat_events_path(from)).await?;
  listener_files::write_listener(&home, place.platform, place.key, &file, guard)?;
  let arrival = json!({
    "type": event_types::SYSTEM,
    "subtype": event_types::LISTENER_SUBTYPE,
    event_types::LISTENER_KIND: event_types::LISTENER_MOVED_HERE,
    event_types::LISTENER_LABEL: place.label,
    event_types::LISTENER_SCOPE: place.scope,
    event_types::LISTENER_COUNT: waiting.len(),
    event_types::FROM_SESSION_ID: from,
    event_types::LISTENER_FROM_SESSION_NAME: from_name,
  });
  let event = store.append_chat_event(place.to, arrival).await?;
  store.announce_appended_event(place.to, &event, to_epoch).await?;
  Ok(())
}

/// Whether `session_id` has an armed wake whose label starts with `prefix`.
async fn has_wake(handles: &Handles, session_id: &str, prefix: &str) -> StoreResult<bool> {
  let triggers = handles.triggers.list_triggers(session_id).await.map_err(store_error)?;
  Ok(triggers.iter().any(|trigger| trigger.message.starts_with(prefix)))
}

/// Cancel every wake of `session_id` whose label starts with `prefix`.
pub async fn cancel_wakes(handles: &Handles, session_id: &str, prefix: &str) -> StoreResult<()> {
  let triggers = &handles.triggers;
  for trigger in triggers.list_triggers(session_id).await.map_err(store_error)? {
    if trigger.message.starts_with(prefix) {
      triggers.cancel_trigger(session_id, &trigger.id).await.map_err(store_error)?;
    }
  }
  Ok(())
}

/// Cancel the wake of the platform `name` in `session_id` unless a waiting message of another of its places still needs
/// it. Waiting messages of a released place are no longer pending by then.
pub async fn cancel_idle_wake(
  handles: &Handles,
  session_id: &str,
  name: &str,
  prefix: &str,
) -> StoreResult<()> {
  let waiting = handles.tasks.dispatch.pending_inputs(session_id)?;
  if waiting.iter().any(|event| event.to_value().pointer(&format!("/{name}/place")).is_some()) {
    return Ok(());
  }
  cancel_wakes(handles, session_id, prefix).await
}

/// Arm the wake a batch of moved messages starts in `session_id`, at the quiet delay from now.
pub async fn arm_wake(handles: &Handles, session_id: &str, label: &str) -> StoreResult<()> {
  handles
    .triggers
    .create_trigger(session_id, FOLLOW_QUIET_SECONDS, label, None, None, None, false)
    .await
    .map_err(store_error)?;
  Ok(())
}

fn store_error(error: impl Display) -> StoreError {
  StoreError::new(error.to_string())
}

/// One place a session holds, with its platform's hook.
struct Held {
  platform: &'static str,
  hook: Arc<dyn ListenerPlatform>,
  key: String,
  file: ListenerFile,
}

/// Every place `session_id` holds, on every registered platform.
fn held_places(handles: &Handles, session_id: &str) -> StoreResult<Vec<Held>> {
  let features = &handles.features;
  let home = features.config.get().map_err(store_error)?.charliebot_home.clone();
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
fn waiting_by_place(
  handles: &Handles,
  session_id: &str,
  held: &[Held],
) -> StoreResult<BTreeMap<usize, Vec<Value>>> {
  let mut by_place: BTreeMap<usize, Vec<Value>> = BTreeMap::new();
  if held.is_empty() {
    return Ok(by_place);
  }
  let session = handles.features.store.get_session_cached_or_read_sync(session_id)?;
  for input in handles.tasks.dispatch.all_pending_inputs(session_id)? {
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
  handles: &Handles,
  session_id: &str,
  platform: &str,
  key: &str,
) -> StoreResult<Vec<Value>> {
  let held = held_places(handles, session_id)?;
  let index = held.iter().position(|place| place.platform == platform && place.key == key);
  let mut by_place = waiting_by_place(handles, session_id, &held)?;
  Ok(index.and_then(|index| by_place.remove(&index)).unwrap_or_default())
}

/// What an elone moved: the two sessions, and the platforms it reached with their counts of moved waiting messages.
struct Moved {
  source: String,
  successor: String,
  platforms: BTreeMap<&'static str, usize>,
}

/// The elone's move of every place of its source: the store calls it under the control guard (`ElonePlaces`), and
/// `finish` then settles the wakes and the sidebar rows, whether the elone succeeded or not.
pub struct EloneMove {
  handles: Arc<Handles>,
  moved: Mutex<Option<Moved>>,
}

impl EloneMove {
  pub fn new(handles: Arc<Handles>) -> Self {
    Self { handles, moved: Mutex::new(None) }
  }

  /// Re-home the wakes and refresh both sidebar rows after the elone ran. A platform whose waiting messages moved, or
  /// whose wake was armed on the source, gets one wake in the successor; the source keeps none that nothing waits for.
  pub async fn finish(self) -> StoreResult<()> {
    let Some(Moved { source, successor, platforms }) =
      self.moved.into_inner().expect("the elone move record is not poisoned")
    else {
      return Ok(());
    };
    mark_sidebar_dirty(&source);
    mark_sidebar_dirty(&successor);
    let handles = &self.handles;
    for (name, hook) in handles.features.hooks.listener_platforms() {
      let Some(&waiting) = platforms.get(name) else { continue };
      let armed = has_wake(handles, &source, hook.wake_prefix()).await?;
      cancel_idle_wake(handles, &source, name, hook.wake_prefix()).await?;
      if waiting > 0 || armed {
        cancel_wakes(handles, &successor, hook.wake_prefix()).await?;
        arm_wake(handles, &successor, &hook.wake_label()).await?;
      }
    }
    Ok(())
  }
}

impl ElonePlaces for EloneMove {
  fn waiting_place_inputs(&self, source_id: &str) -> StoreResult<HashSet<String>> {
    let held = held_places(&self.handles, source_id)?;
    Ok(
      waiting_by_place(&self.handles, source_id, &held)?
        .into_values()
        .flatten()
        .filter_map(|input| input.get("id").and_then(Value::as_str).map(str::to_string))
        .collect(),
    )
  }

  fn move_places_locked<'a>(
    &'a self,
    guard: &'a ControlGuard,
    source_id: &'a str,
    successor_id: &'a str,
  ) -> StoreHookFuture<'a, ()> {
    Box::pin(async move {
      let held = held_places(&self.handles, source_id)?;
      let mut waiting = waiting_by_place(&self.handles, source_id, &held)?;
      *self.moved.lock().expect("the elone move record is not poisoned") = Some(Moved {
        source: source_id.to_string(),
        successor: successor_id.to_string(),
        platforms: held.iter().map(|place| (place.platform, 0)).collect(),
      });
      for (index, place) in held.iter().enumerate() {
        let inputs = waiting.remove(&index).unwrap_or_default();
        let moving = PlaceMove {
          platform: place.platform,
          key: &place.key,
          label: &place.file.label,
          scope: scope_of_key(place.hook.as_ref(), &place.key),
          file: &place.file,
          to: successor_id,
        };
        move_place_locked(&self.handles, guard, &moving, &inputs).await?;
        if let Some(moved) =
          self.moved.lock().expect("the elone move record is not poisoned").as_mut()
        {
          *moved.platforms.entry(place.platform).or_default() += inputs.len();
        }
      }
      Ok(())
    })
  }
}
