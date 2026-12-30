//! Moving a listened chat place from one session to another, or off its session: the one owner of the transfer's steps,
//! which an attach with `move`, a removal and an elone share.
//!
//! The caller holds the place's lock over the whole transfer, so no message arrives for the place and nothing else
//! changes its listener file. The waiting messages are copied into the new session; once the copies are on disk,
//! [`settle`] records `listener_moved` in the old session, and once that record is on disk it changes the session the
//! listener file names (the label and read points stay) and records the new session's side
//! (`listener_moved::repoint`). No step waits for the disk
//! under the control lock, and between the copies and the record an [`InputHold`] keeps every round from claiming a moved
//! message. An event is announced only once it is on disk. The wakes are cancelled and armed with the control lock free,
//! since the trigger manager takes its own locks. The wake of the session that takes a place is armed while the caller
//! still holds that session's lock, so no elone or archive closes the session before it has the wake.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Display;
use std::sync::{Arc, Mutex};

use charliebot_core::event_types;
use charliebot_services::listener::FOLLOW_QUIET_SECONDS;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::listener_moved::{self, Departure};
use charliebot_store::session_fork::ElonePlaces;
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use charliebot_store::{
  ChatEvent, ControlGuard, PlaceGuard, RECEIVING_SESSION, Store, StoreError, StoreHookFuture,
  StoreResult, live_append,
};
use charliebot_tasks::listener_inputs::{self, held_places, waiting_by_place};
use serde_json::Value;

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

/// Events appended by a transfer, each with its session and the live epoch its announcement takes.
type Appended = Vec<(String, ChatEvent, Option<u64>)>;

/// Copy one place's `waiting` inputs into the session that takes it.
async fn copy_place(
  handles: &Handles,
  guard: &ControlGuard,
  place: &PlaceMove<'_>,
  waiting: &[Value],
) -> StoreResult<(Departure, Appended)> {
  let store = &handles.features.store;
  let inputs = store.hold_inputs(waiting)?;
  let epoch = store.live_aggregator_epoch(place.to);
  let copies = listener_moved::copy_waiting_inputs(store, guard, place.to, waiting)?;
  let departure = Departure {
    platform: place.platform.to_string(),
    key: place.key.to_string(),
    file: place.file.clone(),
    label: place.label.to_string(),
    scope: place.scope.to_string(),
    kind: event_types::LISTENER_MOVED_AWAY,
    to: Some((place.to.to_string(), store.session_name(place.to).await?)),
    inputs,
  };
  let appended = copies.into_iter().map(|event| (place.to.to_string(), event, epoch)).collect();
  Ok((departure, appended))
}

/// Move one place with its waiting inputs, and return how many moved. The caller holds the place's lock and no control
/// guard.
pub async fn move_place(handles: &Handles, place: &PlaceMove<'_>) -> StoreResult<usize> {
  let store = &handles.features.store;
  // The first build reads the whole log, so it runs before the lock.
  for session_id in [place.to, &place.file.session_id] {
    store.prime_aggregator(session_id).await?;
  }
  let sources = [place.file.session_id.as_str(), place.to];
  let guard = store.control_lock_with_facts(&sources).await?;
  let waiting =
    waiting_inputs_of_place(handles, &place.file.session_id, place.platform, place.key)?;
  let (departure, copies) = copy_place(handles, &guard, place, &waiting).await?;
  guard.release().await?;
  announce(store, copies).await?;
  let moved = departure.inputs.ids.len();
  settle(handles, store.control_lock_with_facts(&sources).await?, &[departure]).await?;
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
    let epoch = store.live_aggregator_epoch(from);
    let record = departure.record(store, &guard, &departure.inputs.ids)?;
    records.push((from.clone(), record, epoch));
    recorded.push(departure);
  }
  guard.release().await?;
  announce(store, records).await?;

  listener_moved::repoint(store, &recorded).await
}

async fn announce(store: &Arc<Store>, appended: Appended) -> StoreResult<()> {
  for (session_id, event, epoch) in appended {
    live_append::announce_without_cold_build(store, &session_id, &event, epoch).await?;
  }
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

/// The waiting inputs of the place `key` on `platform` that `session_id` holds.
pub fn waiting_inputs_of_place(
  handles: &Handles,
  session_id: &str,
  platform: &str,
  key: &str,
) -> StoreResult<Vec<Value>> {
  listener_inputs::waiting_inputs_of_place(
    &handles.features,
    &handles.tasks.dispatch,
    session_id,
    platform,
    key,
  )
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
      let held = held_places(&self.handles.features, source_id)?;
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
      if held_places(&self.handles.features, source_id)?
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
    store.prime_aggregator(&source).await?;
    settle(handles, store.control_lock_with_facts(&[&source, &successor]).await?, &departures)
      .await?;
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
    let held = held_places(&self.handles.features, source_id)?;
    Ok(
      waiting_by_place(&self.handles.features, &self.handles.tasks.dispatch, source_id, &held)?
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
      let held = held_places(&handles.features, source_id)?;
      let mut waiting =
        waiting_by_place(&handles.features, &handles.tasks.dispatch, source_id, &held)?;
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
