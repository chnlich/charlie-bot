//! Attaching a listener to a place, moving the place from the session that holds it, and removing a session's listener.
//!
//! The listener file, the waiting messages and the events change under the store's control lock, which also covers the
//! arrival lookup, so a message lands in one session only. The wakes are cancelled and armed after that lock is
//! released, since the trigger manager takes its own locks. A place's waiting messages move with it: they are copied
//! into the new session, and the old session records a `listener_moved` event that makes them no longer pending. Each
//! event names its kind, the place label and scope, and the other session, so the page draws it from those fields. The
//! old session's wake for the place is cancelled. A session that attaches to a second place first leaves the first one.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_registry::FeatureContext;
use charliebot_registry::listener::{ListenerPlatform, ResolvedPlace, scope_of_key};
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::listener_moved::{self, ReleasedPlace};
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use charliebot_store::{ChatEvent, ControlGuard, Store};
use charliebot_triggers::triggers::TriggerManager;
use serde_json::{Value, json};

use crate::listener::arrival::home_of;
use crate::thread_base::{FOLLOW_QUIET_SECONDS, ThreadDetail, ThreadReplyError};

/// The listener platform a link names, with the place it names as the platform reads it. With `wanted`, only that
/// platform's hook may claim the link.
async fn place_of_link(
  features: &FeatureContext,
  link: &str,
  wanted: Option<&str>,
) -> Result<(&'static str, Arc<dyn ListenerPlatform>, ResolvedPlace), ThreadReplyError> {
  for (name, platform) in features.registry.listener_platforms() {
    if wanted.is_some_and(|wanted| wanted != name) {
      continue;
    }
    if let Some(resolved) = platform.resolve_link(features, link).await {
      let place = resolved.map_err(|error| {
        ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, format!("{name} cannot read this place: {error:#}"))
      })?;
      return Ok((name, platform, place));
    }
  }
  let named = wanted.unwrap_or("Slack, Discord or Feishu");
  Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, format!("The link names no {named} place")))
}

/// The one listener a session holds, on any platform: the platform name, the place key and its file.
fn listener_of(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Option<(&'static str, String, ListenerFile)>, ThreadReplyError> {
  let home = home_of(features)?;
  let mut found = None;
  for (name, _) in features.registry.listener_platforms() {
    if let Some((key, file)) = listener_files::listener_of_session(&home, name, session_id)? {
      if found.is_some() {
        return Err(ThreadReplyError::failure(format!("session {session_id} listens to two places")));
      }
      found = Some((name, key, file));
    }
  }
  Ok(found)
}

/// The waiting inputs of `session_id` that came from the place `key` on `platform`: the stored inputs no round has
/// claimed yet, whose platform block names the place.
fn waiting_inputs_of_place(
  features: &FeatureContext,
  session_id: &str,
  platform: &str,
  key: &str,
) -> Result<Vec<Value>, ThreadReplyError> {
  let dispatcher =
    features.startup.require::<charliebot_tasks::dispatch::Dispatcher>().map_err(ThreadReplyError::failure)?;
  let waiting: Vec<ChatEvent> = dispatcher.pending_inputs(session_id)?;
  Ok(
    waiting
      .iter()
      .map(ChatEvent::to_value)
      .filter(|event| event.pointer(&format!("/{platform}/place")).and_then(Value::as_str) == Some(key))
      .collect(),
  )
}

/// Cancel every wake of `session_id` whose label starts with `prefix`.
async fn cancel_wakes(features: &FeatureContext, session_id: &str, prefix: &str) -> Result<(), ThreadReplyError> {
  let triggers = features.startup.require::<Arc<TriggerManager>>().map_err(ThreadReplyError::failure)?;
  for trigger in triggers.list_triggers(session_id).await.map_err(ThreadReplyError::failure)? {
    if trigger.message.starts_with(prefix) {
      triggers.cancel_trigger(session_id, &trigger.id).await.map_err(ThreadReplyError::failure)?;
    }
  }
  Ok(())
}

/// Arm the wake a batch of moved messages starts in `session_id`, at the quiet delay from now.
async fn arm_wake(features: &FeatureContext, session_id: &str, label: &str) -> Result<(), ThreadReplyError> {
  let triggers = features.startup.require::<Arc<TriggerManager>>().map_err(ThreadReplyError::failure)?;
  triggers
    .create_trigger(session_id, FOLLOW_QUIET_SECONDS, label, None, None, None, false)
    .await
    .map_err(ThreadReplyError::failure)?;
  Ok(())
}

/// The listener platform registered under `name`.
fn platform_named(features: &FeatureContext, name: &str) -> Result<Arc<dyn ListenerPlatform>, ThreadReplyError> {
  features
    .registry
    .listener_platforms()
    .find(|(platform, _)| *platform == name)
    .map(|(_, platform)| platform)
    .ok_or_else(|| ThreadReplyError::failure(format!("no listener platform named {name}")))
}

/// The wake prefix of the platform `name`, as the registry names it.
fn wake_prefix_of(features: &FeatureContext, name: &str) -> Result<String, ThreadReplyError> {
  Ok(platform_named(features, name)?.wake_prefix().to_string())
}

/// The scope of the place `key` names on `name`: a thread of a channel, or the whole channel.
fn scope_of(features: &FeatureContext, name: &str, key: &str) -> Result<&'static str, ThreadReplyError> {
  Ok(scope_of_key(platform_named(features, name)?.as_ref(), key))
}

/// The session's name, which the events that name a session show.
async fn name_of(store: &Store, session_id: &str) -> Result<String, ThreadReplyError> {
  Ok(store.get_session(session_id).await?.map(|meta| meta.name).unwrap_or_default())
}

/// One listener place a session holds: its platform, its file key and the label the page shows for it.
struct Held<'a> {
  platform: &'a str,
  key: &'a str,
  label: &'a str,
}

/// Take a listener off its session under the control guard: the place's waiting messages stop being pending in the
/// session, its file goes, and the `listener_moved` record names the departure (`kind`). Returns the count of messages
/// withdrawn.
async fn release_listener(
  features: &FeatureContext,
  guard: &ControlGuard,
  session_id: &str,
  epoch: u64,
  held: &Held<'_>,
  kind: &'static str,
) -> Result<usize, ThreadReplyError> {
  let waiting = waiting_inputs_of_place(features, session_id, held.platform, held.key)?;
  let place = ReleasedPlace {
    platform: held.platform,
    key: held.key,
    label: held.label,
    scope: scope_of(features, held.platform, held.key)?,
    kind,
    to: None,
  };
  let appended = listener_moved::release_waiting_inputs(&features.store, guard, session_id, &place, &waiting).await?;
  for event in &appended {
    features.store.announce_appended_event(session_id, event, epoch).await?;
  }
  listener_files::remove_listener(&home_of(features)?, held.platform, held.key, guard)?;
  Ok(waiting.len())
}

/// Append one listener `system` event to the session under the control guard, and announce it.
async fn listener_event(
  store: &Store,
  _guard: &ControlGuard,
  session_id: &str,
  epoch: u64,
  record: Value,
) -> Result<(), ThreadReplyError> {
  let event = store.append_chat_event(session_id, record).await?;
  store.announce_appended_event(session_id, &event, epoch).await?;
  Ok(())
}

/// The session a place moved from: its id, its name and the read points the place carried.
struct MovedFrom {
  session_id: String,
  name: String,
  read_points: BTreeMap<String, String>,
}

/// Attach the place `link` names to `session_id` (`PUT .../listener`). A place another session holds moves only with
/// `move_place`; without it the answer is 409 naming the holder. A session that held another place leaves that place
/// first. Returns the listener, the session the place moved from, and the count of waiting messages that moved.
pub async fn attach(
  features: &Arc<FeatureContext>,
  session_id: &str,
  link: &str,
  wanted: Option<&str>,
  move_place: bool,
) -> Result<Value, ThreadReplyError> {
  let store = &features.store;
  let session_name = store
    .get_session(session_id)
    .await?
    .ok_or_else(|| {
      ThreadReplyError::refused(StatusCode::NOT_FOUND, charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL)
    })?
    .name;
  let (name, platform, place) = place_of_link(features, link, wanted).await?;
  // A place can be listened to only when its platform's posts carry the posting session, which is how a listener
  // skips the session's own posts. A platform without that mark attaches nothing yet.
  if !platform.marks_own_posts() {
    return Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("a {name} place cannot be attached yet; this release attaches Slack places"),
    ));
  }
  let home = home_of(features)?;
  let epoch = store.prime_aggregator(session_id).await?;
  let guard = store.control_lock().await;
  let holder = listener_files::read_listener(&home, name, &place.key)?;
  if let Some(file) = holder.as_ref().filter(|file| file.session_id == session_id) {
    return Ok(json!({
      "listener": {"platform": name, "place": place.key, "label": file.label},
      "moved_from": null,
      "moved_messages": 0,
    }));
  }
  if let Some(file) = holder.as_ref().filter(|_| !move_place) {
    let holder_name = name_of(store, &file.session_id).await?;
    return Err(ThreadReplyError {
      status: StatusCode::CONFLICT,
      detail: ThreadDetail::Structured(json!({"held_by": {"session_id": file.session_id, "name": holder_name}})),
    });
  }

  // One place per session: the session's previous place leaves before the new one is written.
  let previous = listener_of(features, session_id)?;
  let mut left_previous = None;
  if let Some((previous_name, previous_key, previous_file)) = &previous {
    let held = Held { platform: previous_name, key: previous_key, label: &previous_file.label };
    release_listener(features, &guard, session_id, epoch, &held, event_types::LISTENER_SWITCHED).await?;
    left_previous = Some(*previous_name);
  }

  let scope = scope_of(features, name, &place.key)?;
  let (moved_from, moved) = match holder {
    Some(file) => {
      let moved = waiting_inputs_of_place(features, &file.session_id, name, &place.key)?;
      let released = ReleasedPlace {
        platform: name,
        key: &place.key,
        label: &place.label,
        scope,
        kind: event_types::LISTENER_MOVED_AWAY,
        to: Some((session_id, session_name.as_str())),
      };
      let stored = listener_moved::release_waiting_inputs(store, &guard, &file.session_id, &released, &moved).await?;
      let holder_epoch = store.prime_aggregator(&file.session_id).await?;
      let old = stored.first();
      if let Some(old) = old {
        store.announce_appended_event(&file.session_id, old, holder_epoch).await?;
      }
      let events_after_first = stored.iter().skip(1);
      for event in events_after_first {
        store.announce_appended_event(session_id, event, epoch).await?;
      }
      let moved_from = MovedFrom {
        name: name_of(store, &file.session_id).await?,
        session_id: file.session_id,
        read_points: file.read_points,
      };
      (Some(moved_from), moved)
    }
    None => (None, Vec::new()),
  };
  let read_points = match &moved_from {
    Some(from) => from.read_points.clone(),
    None => place.newest.iter().map(|newest| (place.read_key.clone(), newest.clone())).collect(),
  };
  let file = ListenerFile { session_id: session_id.to_string(), label: place.label.clone(), read_points };
  listener_files::write_listener(&home, name, &place.key, &file, &guard)?;
  let arrival = match &moved_from {
    Some(from) => json!({
      "type": event_types::SYSTEM,
      "subtype": event_types::LISTENER_SUBTYPE,
      event_types::LISTENER_KIND: event_types::LISTENER_MOVED_HERE,
      event_types::LISTENER_LABEL: place.label,
      event_types::LISTENER_SCOPE: scope,
      event_types::LISTENER_COUNT: moved.len(),
      event_types::FROM_SESSION_ID: from.session_id,
      event_types::LISTENER_FROM_SESSION_NAME: from.name,
    }),
    None => json!({
      "type": event_types::SYSTEM,
      "subtype": event_types::LISTENER_SUBTYPE,
      event_types::LISTENER_KIND: event_types::LISTENER_ATTACHED,
      event_types::LISTENER_LABEL: place.label,
      event_types::LISTENER_SCOPE: scope,
    }),
  };
  listener_event(store, &guard, session_id, epoch, arrival).await?;
  drop(guard);

  if let Some(previous_name) = left_previous {
    cancel_wakes(features, session_id, &wake_prefix_of(features, previous_name)?).await?;
  }
  if let Some(from) = &moved_from {
    cancel_wakes(features, &from.session_id, &wake_prefix_of(features, name)?).await?;
  }
  mark_sidebar_dirty(session_id);
  if let Some(from) = &moved_from {
    mark_sidebar_dirty(&from.session_id);
  }
  let moved_count = moved.len();
  if !moved.is_empty() {
    cancel_wakes(features, session_id, platform.wake_prefix()).await?;
    arm_wake(features, session_id, &platform.wake_label()).await?;
  }
  Ok(json!({
    "listener": {"platform": name, "place": place.key, "label": place.label},
    "moved_from": moved_from.map(|from| from.session_id),
    "moved_messages": moved_count,
  }))
}

/// Remove the listener of `session_id` (`DELETE .../listener`). The place's waiting messages stop being pending in the
/// session, its wake is cancelled and its file goes. Returns the count of waiting messages withdrawn. A session that
/// listens to no place is 404.
pub async fn remove(features: &Arc<FeatureContext>, session_id: &str) -> Result<Value, ThreadReplyError> {
  let (name, key, file) = listener_of(features, session_id)?
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::NOT_FOUND, "Session listens to no place"))?;
  let epoch = features.store.prime_aggregator(session_id).await?;
  let guard = features.store.control_lock().await;
  let held = Held { platform: name, key: &key, label: &file.label };
  let withdrawn = release_listener(features, &guard, session_id, epoch, &held, event_types::LISTENER_REMOVED).await?;
  drop(guard);
  cancel_wakes(features, session_id, &wake_prefix_of(features, name)?).await?;
  mark_sidebar_dirty(session_id);
  Ok(json!({"withdrawn_messages": withdrawn}))
}
