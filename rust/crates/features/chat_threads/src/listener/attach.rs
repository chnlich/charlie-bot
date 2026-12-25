//! Attaching a listener to a place, moving the place from the session that holds it, and removing a session's listener.
//!
//! The move itself is `listener_move`'s, which an elone shares. A removal's file, waiting messages and events change
//! under the store's control lock, which also covers the arrival lookup. Each event names its kind, the place label and scope, and the other session, so the page draws it from those fields. The
//! old session's wake is cancelled when no other place of the platform has a waiting message there. A session holds any
//! number of places: an attach adds one and leaves the others as they are.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::listener::{ListenerPlatform, ResolvedPlace, scope_of_key};
use charliebot_session_api::Handles;
use charliebot_session_api::listener_move::{self, PlaceMove};
use charliebot_store::listener_files::{self, AttachedListener, ListenerFile};
use charliebot_store::listener_moved::{self, ReleasedPlace};
use charliebot_store::metadata::TaskProfile;
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use charliebot_store::{ChatEvent, ControlGuard, Store};
use serde_json::{Value, json};

use crate::listener::arrival::home_of;
use crate::thread_base::{ThreadDetail, ThreadReplyError};

/// The listener platform a link names, with the place it names as the platform reads it. With `wanted`, only that
/// platform's hook may claim the link.
async fn place_of_link(
  features: &FeatureContext,
  link: &str,
  wanted: Option<&str>,
) -> Result<(&'static str, Arc<dyn ListenerPlatform>, ResolvedPlace), ThreadReplyError> {
  for (name, platform) in features.hooks.listener_platforms() {
    if wanted.is_some_and(|wanted| wanted != name) {
      continue;
    }
    if let Some(resolved) = platform.resolve_link(link).await {
      let place = resolved.map_err(|error| {
        ThreadReplyError::refused(
          StatusCode::UNPROCESSABLE_ENTITY,
          format!("{name} cannot read this place: {error:#}"),
        )
      })?;
      return Ok((name, platform, place));
    }
  }
  let detail = match wanted {
    Some(wanted) => format!("The link names no {wanted} place"),
    None => {
      "The link names no Slack, Discord or Feishu place and no GitHub pull request".to_string()
    }
  };
  Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, detail))
}

/// The waiting inputs a removal withdraws from `session_id`: the stored inputs no round has claimed yet, whose platform
/// block names the place `key` on `platform`. A summons names no place, so it stays and the session answers it.
fn withdrawn_inputs_of_place(
  handles: &Handles,
  session_id: &str,
  platform: &str,
  key: &str,
) -> Result<Vec<Value>, ThreadReplyError> {
  let waiting: Vec<ChatEvent> = handles.tasks.dispatch.pending_inputs(session_id)?;
  Ok(
    waiting
      .iter()
      .map(ChatEvent::to_value)
      .filter(|event| {
        event.pointer(&format!("/{platform}/place")).and_then(Value::as_str) == Some(key)
      })
      .collect(),
  )
}

/// The listener platform registered under `name`.
fn platform_named(
  features: &FeatureContext,
  name: &str,
) -> Result<Arc<dyn ListenerPlatform>, ThreadReplyError> {
  features
    .hooks
    .listener_platforms()
    .find(|(platform, _)| *platform == name)
    .map(|(_, platform)| platform)
    .ok_or_else(|| ThreadReplyError::failure(format!("no listener platform named {name}")))
}

/// The scope of the place `key` names on `name`: a thread of a channel, or the whole channel.
fn scope_of(
  features: &FeatureContext,
  name: &str,
  key: &str,
) -> Result<&'static str, ThreadReplyError> {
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
  handles: &Handles,
  guard: &ControlGuard,
  session_id: &str,
  epoch: u64,
  held: &Held<'_>,
  kind: &'static str,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let waiting = withdrawn_inputs_of_place(handles, session_id, held.platform, held.key)?;
  let place = ReleasedPlace {
    platform: held.platform,
    key: held.key,
    label: held.label,
    scope: scope_of(features, held.platform, held.key)?,
    kind,
    to: None,
  };
  let appended =
    listener_moved::release_waiting_inputs(&features.store, guard, session_id, &place, &waiting)
      .await?;
  for event in &appended {
    features.store.announce_appended_event(session_id, event, epoch).await?;
  }
  // The file goes only once the listener_moved record is durable: a rolled-back record would leave the
  // withdrawn inputs pending with no listener left to move them again.
  guard.wait_appends_durable(&features.store.chat_events_path(session_id)).await?;
  listener_files::remove_listener(&home_of(features)?, held.platform, held.key, guard)?;
  Ok(waiting.len())
}

/// Append one listener `system` event to the session under the control guard, and announce it.
async fn listener_event(
  store: &Store,
  guard: &ControlGuard,
  session_id: &str,
  epoch: u64,
  record: Value,
) -> Result<(), ThreadReplyError> {
  let event = store.append_chat_event_locked(guard, session_id, record)?;
  store.announce_appended_event(session_id, &event, epoch).await?;
  Ok(())
}

/// The nearest manager above the worker session `session_id`, or the session itself when it is no worker.
async fn manager_of(store: &Store, session_id: &str) -> Result<String, ThreadReplyError> {
  let mut id = session_id.to_string();
  loop {
    let meta = store.load_task_meta(&id).await?;
    if meta.profile != TaskProfile::Worker {
      return Ok(id);
    }
    id = meta.task_parent_id.ok_or_else(|| {
      ThreadReplyError::refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("worker {session_id} has no manager above it to listen for it"),
      )
    })?;
  }
}

/// Complete what waited for the pull requests of `session_id`, once a place of a platform that holds the archive left
/// it.
async fn recheck_after_left(
  handles: &Arc<Handles>,
  platform: &dyn ListenerPlatform,
  session_id: &str,
) -> Result<(), ThreadReplyError> {
  if platform.holds_archive() {
    handles.tasks.completion.recheck_after_listener_left(session_id).await?;
  }
  Ok(())
}

/// Attach the place `link` names to `session_id` (`PUT .../listener`). A place another session holds moves only with
/// `move_place`; without it the answer is 409 naming the holder. The session's other places are untouched. Returns the
/// listener, the session the place moved from, and the count of waiting messages that moved. `from_run` marks a request
/// of the session's own run: a platform that says so attaches a worker's place to its manager.
pub async fn attach(
  handles: &Arc<Handles>,
  session_id: &str,
  link: &str,
  wanted: Option<&str>,
  move_place: bool,
  from_run: bool,
) -> Result<Value, ThreadReplyError> {
  let features = &handles.features;
  let store = &features.store;
  let (name, platform, place) = place_of_link(features, link, wanted).await?;
  let manager;
  let session_id = if from_run && platform.listens_for_manager() {
    manager = manager_of(store, session_id).await?;
    manager.as_str()
  } else {
    session_id
  };
  if store.get_session(session_id).await?.is_none() {
    return Err(ThreadReplyError::refused(
      StatusCode::NOT_FOUND,
      charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL,
    ));
  }
  let home = home_of(features)?;
  let epoch = store.prime_aggregator(session_id).await?;
  let guard = store.control_lock().await;
  let holder = listener_files::read_listener(&home, name, &place.key)?;
  if let Some(file) = holder.as_ref().filter(|file| file.session_id == session_id) {
    guard.release().await?;
    return Ok(json!({
      "listener": file.attached(name, &place.key),
      "moved_from": null,
      "moved_messages": 0,
    }));
  }
  if let Some(file) = holder.as_ref().filter(|_| !move_place) {
    let holder_name = name_of(store, &file.session_id).await?;
    return Err(ThreadReplyError {
      status: StatusCode::CONFLICT,
      detail: ThreadDetail::Structured(
        json!({"held_by": {"session_id": file.session_id, "name": holder_name}}),
      ),
    });
  }

  let scope = scope_of(features, name, &place.key)?;
  let (moved_from, moved) = match holder {
    Some(file) => {
      let moved =
        listener_move::waiting_inputs_of_place(handles, &file.session_id, name, &place.key)?;
      let moving = PlaceMove {
        platform: name,
        key: &place.key,
        label: &place.label,
        scope,
        file: &file,
        to: session_id,
      };
      listener_move::move_place_locked(handles, &guard, &moving, &moved).await?;
      (Some(file.session_id), moved)
    }
    None => {
      let read_points =
        place.newest.iter().map(|newest| (place.read_key.clone(), newest.clone())).collect();
      let file = ListenerFile {
        session_id: session_id.to_string(),
        label: place.label.clone(),
        read_points,
      };
      listener_files::write_listener(&home, name, &place.key, &file, &guard)?;
      let arrival = json!({
        "type": event_types::SYSTEM,
        "subtype": event_types::LISTENER_SUBTYPE,
        event_types::LISTENER_KIND: event_types::LISTENER_ATTACHED,
        event_types::LISTENER_LABEL: place.label,
        event_types::LISTENER_SCOPE: scope,
      });
      listener_event(store, &guard, session_id, epoch, arrival).await?;
      (None, Vec::new())
    }
  };
  guard.release().await?;

  if let Some(from) = &moved_from {
    listener_move::cancel_idle_wake(handles, from, name, platform.wake_prefix()).await?;
    recheck_after_left(handles, platform.as_ref(), from).await?;
  }
  mark_sidebar_dirty(session_id);
  if let Some(from) = &moved_from {
    mark_sidebar_dirty(from);
  }
  let moved_count = moved.len();
  if !moved.is_empty() {
    listener_move::cancel_wakes(handles, session_id, platform.wake_prefix()).await?;
    listener_move::arm_wake(handles, session_id, &platform.wake_label()).await?;
  }
  Ok(json!({
    "listener": AttachedListener { platform: name, place: &place.key, label: &place.label },
    "moved_from": moved_from,
    "moved_messages": moved_count,
  }))
}

/// Remove one place from `session_id` (`DELETE .../listener`), named by its platform and file key. The place's waiting
/// messages stop being pending in the session, its file goes, and the platform's wake is cancelled unless another place
/// has a waiting message. Returns the count of waiting messages withdrawn. A place the session does not hold is 404.
pub async fn remove(
  handles: &Arc<Handles>,
  session_id: &str,
  platform: &str,
  key: &str,
) -> Result<Value, ThreadReplyError> {
  let features = &handles.features;
  let not_held =
    || ThreadReplyError::refused(StatusCode::NOT_FOUND, "Session listens to no such place");
  let (name, _) =
    features.hooks.listener_platforms().find(|(name, _)| *name == platform).ok_or_else(not_held)?;
  if listener_files::check_plain_key(key).is_err() {
    return Err(not_held());
  }
  let home = home_of(features)?;
  let epoch = features.store.prime_aggregator(session_id).await?;
  let guard = features.store.control_lock().await;
  let file = listener_files::read_listener(&home, name, key)?
    .filter(|file| file.session_id == session_id)
    .ok_or_else(not_held)?;
  let held = Held { platform: name, key, label: &file.label };
  let withdrawn =
    release_listener(handles, &guard, session_id, epoch, &held, event_types::LISTENER_REMOVED)
      .await?;
  guard.release().await?;
  let prefix = platform_named(features, name)?.wake_prefix();
  listener_move::cancel_idle_wake(handles, session_id, name, prefix).await?;
  mark_sidebar_dirty(session_id);
  recheck_after_left(handles, platform_named(features, name)?.as_ref(), session_id).await?;
  Ok(json!({"withdrawn_messages": withdrawn}))
}
