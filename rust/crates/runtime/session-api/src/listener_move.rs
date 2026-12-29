//! Moving a listened chat place from one session to another, or off its session: the one owner of the transfer's steps,
//! which an attach with `move`, a removal and an elone share.
//!
//! The caller holds the place's lock over the whole transfer, so no message arrives for the place and nothing else
//! changes its listener file. The waiting messages are copied into the new session; once the copies are on disk,
//! [`settle`] records `listener_moved` in the old session, and once that record is on disk it changes the session the
//! listener file names (the label and read points stay) and records the new session's side. No step waits for the disk
//! under the control lock, and between the copies and the record an [`InputHold`] keeps every round from claiming a moved
//! message. An event is announced only once it is on disk. The wakes are cancelled and armed with the control lock free,
//! since the trigger manager takes its own locks. The wake of the session that takes a place is armed while the caller
//! still holds that session's lock, so no elone or archive closes the session before it has the wake.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Display;
use std::sync::{Arc, Mutex};

use charliebot_core::event_types;
use charliebot_services::listener::{FOLLOW_QUIET_SECONDS, ListenerPlatform};
use charliebot_store::held_inputs::InputHold;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::listener_moved::{self, ReleasedPlace};
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::session_fork::ElonePlaces;
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use charliebot_store::{
  ChatEvent, ControlGuard, PlaceGuard, RECEIVING_SESSION, Store, StoreError, StoreHookFuture,
  StoreResult,
};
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

/// Events appended by a transfer, each with its session and the epoch its announcement takes.
type Appended = Vec<(String, ChatEvent, u64)>;

/// Copy one place's `waiting` inputs into the session that takes it.
async fn copy_place(
  handles: &Handles,
  guard: &ControlGuard,
  place: &PlaceMove<'_>,
  waiting: &[Value],
) -> StoreResult<(Departure, Appended)> {
  let store = &handles.features.store;
  let inputs = store.hold_inputs(waiting)?;
  let epoch = store.prime_aggregator(place.to).await?;
  let copies = listener_moved::copy_waiting_inputs(store, guard, place.to, waiting)?;
  let departure = Departure {
    platform: place.platform.to_string(),
    key: place.key.to_string(),
    file: place.file.clone(),
    label: place.label.to_string(),
    scope: place.scope.to_string(),
    kind: event_types::LISTENER_MOVED_AWAY,
    to: Some((place.to.to_string(), session_name(handles, place.to).await?)),
    inputs,
  };
  let appended = copies.into_iter().map(|event| (place.to.to_string(), event, epoch)).collect();
  Ok((departure, appended))
}

/// Move one place with its waiting inputs, and return how many moved. The caller holds the place's lock and no control
/// guard.
pub async fn move_place(handles: &Handles, place: &PlaceMove<'_>) -> StoreResult<usize> {
  let store = &handles.features.store;
  let guard = store.control_lock().await;
  let waiting =
    waiting_inputs_of_place(handles, &place.file.session_id, place.platform, place.key)?;
  let (departure, copies) = copy_place(handles, &guard, place, &waiting).await?;
  guard.release().await?;
  announce(store, copies).await?;
  let moved = departure.inputs.ids.len();
  settle(handles, store.control_lock().await, &[departure]).await?;
  Ok(moved)
}

/// Record each departure in its old session and, once the records are on disk, change the listener files. The copies of
/// a departure are on disk already; one that a failed fsync rolled back leaves its place as it was.
pub async fn settle(
  handles: &Handles,
  guard: ControlGuard,
  departures: &[Departure],
) -> StoreResult<()> {
  let store = &handles.features.store;
  let mut records = Appended::new();
  let mut recorded = Vec::new();
  for departure in departures {
    if let Some((to, _)) = &departure.to {
      let mut copied = true;
      for id in &departure.inputs.ids {
        copied &= store.stored_event_present_sync(to, id)?;
      }
      if !copied {
        continue;
      }
    }
    let from = &departure.file.session_id;
    let epoch = store.prime_aggregator(from).await?;
    let place = ReleasedPlace {
      platform: &departure.platform,
      key: &departure.key,
      label: &departure.label,
      scope: &departure.scope,
      kind: departure.kind,
      to: departure.to.as_ref().map(|(id, name)| (id.as_str(), name.as_str())),
    };
    let record =
      listener_moved::record_release(store, &guard, from, &place, &departure.inputs.ids)?;
    records.push((from.clone(), record, epoch));
    recorded.push(departure);
  }
  guard.release().await?;
  announce(store, records).await?;

  let home = &store.config().charliebot_home;
  let guard = store.control_lock().await;
  let mut arrivals = Appended::new();
  for departure in recorded {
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
      event_types::LISTENER_FROM_SESSION_NAME: session_name(handles, from).await?,
    });
    let epoch = store.prime_aggregator(to).await?;
    let event = store.append_chat_event_locked(&guard, to, arrival)?;
    arrivals.push((to.clone(), event, epoch));
  }
  guard.release().await?;
  announce(store, arrivals).await
}

async fn announce(store: &Store, appended: Appended) -> StoreResult<()> {
  for (session_id, event, epoch) in appended {
    store.announce_appended_event(&session_id, &event, epoch).await?;
  }
  Ok(())
}

async fn session_name(handles: &Handles, session_id: &str) -> StoreResult<String> {
  let meta = handles.features.store.get_session(session_id).await?;
  Ok(meta.map(|meta| meta.name).unwrap_or_default())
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

/// What an elone has copied so far: the two sessions, the places' departures and the copies.
struct Moved {
  source: String,
  successor: String,
  departures: Vec<Departure>,
  copies: Appended,
}

/// The elone's move of every place of its source. The elone holds its source's lock and the places' locks (`lock_places`)
/// from its start to the end of `finish`. The store calls the copy step under its control guard (`ElonePlaces`), and `finish`, after that
/// guard is released, records the departures, changes the listener files and settles the wakes and the sidebar rows,
/// whether the elone succeeded or not.
pub struct EloneMove {
  handles: Arc<Handles>,
  moved: Mutex<Option<Moved>>,
}

impl EloneMove {
  pub fn new(handles: Arc<Handles>) -> Self {
    Self { handles, moved: Mutex::new(None) }
  }

  /// Take the source's lock and the locks of every place it holds. The source's lock keeps out an attach that moves a
  /// place into the source, which holds no place of the source yet.
  pub async fn lock_places(&self, source_id: &str) -> StoreResult<PlaceGuard> {
    loop {
      let held = held_places(&self.handles, source_id)?;
      let guard = self
        .handles
        .features
        .store
        .place_locks(
          held
            .iter()
            .map(|place| (place.platform, place.key.as_str()))
            .chain([(RECEIVING_SESSION, source_id)]),
        )
        .await;
      // A place that reached the source while the locks were awaited needs its lock too.
      if held_places(&self.handles, source_id)?
        .iter()
        .all(|now| held.iter().any(|place| place.platform == now.platform && place.key == now.key))
      {
        return Ok(guard);
      }
    }
  }

  /// Settle each copied place and re-home the wakes after the elone ran. A platform whose waiting messages moved, or
  /// whose wake was armed on the source, gets one wake in the successor; the source keeps none that nothing waits for.
  pub async fn finish(self) -> StoreResult<()> {
    let Some(Moved { source, successor, departures, copies }) =
      self.moved.into_inner().expect("the elone move record is not poisoned")
    else {
      return Ok(());
    };
    let handles = &self.handles;
    let store = &handles.features.store;
    let mut durable = Appended::new();
    for (session_id, event, epoch) in copies {
      let id = event.to_value()["id"].as_str().unwrap_or_default().to_string();
      // A failed elone's fsync may have rolled a copy back.
      if store.stored_event_present_sync(&session_id, &id)? {
        durable.push((session_id, event, epoch));
      }
    }
    announce(store, durable).await?;
    settle(handles, store.control_lock().await, &departures).await?;
    mark_sidebar_dirty(&source);
    mark_sidebar_dirty(&successor);
    let mut platforms: BTreeMap<&str, usize> = BTreeMap::new();
    for departure in &departures {
      *platforms.entry(&departure.platform).or_default() += departure.inputs.ids.len();
    }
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
      let handles = &self.handles;
      let store = &handles.features.store;
      let held = held_places(handles, source_id)?;
      let mut waiting = waiting_by_place(handles, source_id, &held)?;
      let mut moved = Moved {
        source: source_id.to_string(),
        successor: successor_id.to_string(),
        departures: Vec::new(),
        copies: Vec::new(),
      };
      let copied = async {
        for (index, place) in held.iter().enumerate() {
          let inputs = waiting.remove(&index).unwrap_or_default();
          let moving = PlaceMove {
            platform: place.platform,
            key: &place.key,
            label: &place.file.label,
            scope: place.hook.scope_of_key(&place.key),
            file: &place.file,
            to: successor_id,
          };
          // The file changes after the elone, so a file that cannot be written fails the elone here: it is rewritten
          // unchanged first.
          let home = &store.config().charliebot_home;
          listener_files::write_listener(home, place.platform, &place.key, &place.file, guard)?;
          let (departure, mut copies) = copy_place(handles, guard, &moving, &inputs).await?;
          moved.departures.push(departure);
          moved.copies.append(&mut copies);
        }
        Ok(())
      }
      .await;
      *self.moved.lock().expect("the elone move record is not poisoned") = Some(moved);
      copied
    })
  }
}
