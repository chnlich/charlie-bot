//! Attaching a listener to a place, moving the place from the session that holds it, and removing a session's listener.
//!
//! The move and the removal are `listener_move`'s, which an elone shares. Each operation holds the place's lock, which
//! an arrival takes too, so the file it read stays as it was until it is done. An attach holds its target session's lock
//! with it, which an elone of that session takes. Each event names its kind, the place label and scope, and the other
//! session, so the page draws it from those fields. The old session's wake is cancelled when no other place of the platform has a waiting message there. A session holds any
//! number of places: an attach adds one and leaves the others as they are.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::listener::{ListenerPlatform, ResolvedPlace};
use charliebot_session_api::Handles;
use charliebot_session_api::listener_move::{self, PlaceMove};
use charliebot_store::listener_files::{self, AttachedListener, ListenerFile};
use charliebot_store::listener_moved::Departure;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use charliebot_store::{ChatEvent, RECEIVING_SESSION, Store};
use serde_json::{Value, json};

use crate::listener::arrival::home_of;
use crate::listener::place::listener_hook;
use crate::thread_base::{ThreadDetail, ThreadReplyError, archived_for_follow};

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

/// The session's name, which the events that name a session show.
async fn name_of(store: &Store, session_id: &str) -> Result<String, ThreadReplyError> {
  Ok(store.get_session(session_id).await?.map(|meta| meta.name).unwrap_or_default())
}

/// Whether the session is archived. A session that does not exist is 404.
async fn is_archived(
  features: &FeatureContext,
  session_id: &str,
) -> Result<bool, ThreadReplyError> {
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Err(ThreadReplyError::refused(
      StatusCode::NOT_FOUND,
      charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL,
    ));
  };
  archived_for_follow(features, &meta).await
}

/// The manager above the worker session `session_id`, or the session itself when it is no worker.
async fn manager_of(store: &Store, session_id: &str) -> Result<String, ThreadReplyError> {
  let meta = store.load_task_meta(session_id).await?;
  if meta.profile != TaskProfile::Worker {
    return Ok(meta.id);
  }
  // No worker has a worker above it: the store refuses that at a creation and at a move.
  meta.task_parent_id.ok_or_else(|| {
    ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("worker {session_id} has no manager above it to listen for it"),
    )
  })
}

/// Attach the place `link` names to `session_id` (`PUT .../listener`). A place another session holds moves only with
/// `move_place`; without it the answer is 409 naming the holder. The session's other places are untouched. Returns the
/// listener, the session the place moved from, and the count of waiting messages that moved. `from_run` marks a request
/// of the session's own run: a platform that says so attaches a worker's place to its manager. A target that was open
/// when the request arrived and is archived once the locks are held is 409, and nothing changes.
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
  let was_open = !is_archived(features, session_id).await?;
  let home = home_of(features)?;
  let epoch = store.prime_aggregator(session_id).await?;
  let locks =
    store.place_locks([(name, place.key.as_str()), (RECEIVING_SESSION, session_id)]).await;
  let _ = listener_files::read_listener(&home, name, &place.key);
  let guard = store.control_lock_with_facts(&[session_id]).await?;
  if was_open && is_archived(features, session_id).await? {
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("session {session_id} was archived while the attach waited; nothing is attached"),
    ));
  }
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

  let scope = platform.scope_of_key(&place.key);
  let (moved_from, moved_count) = match holder {
    Some(file) => {
      guard.release().await?;
      let moving = PlaceMove {
        platform: name,
        key: &place.key,
        label: &place.label,
        scope,
        file: &file,
        to: session_id,
      };
      let count = listener_move::move_place(handles, &moving).await?;
      (Some(file.session_id), count)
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
      let event = store.append_chat_event_locked(&guard, session_id, arrival)?;
      guard.release().await?;
      store.announce_appended_event(session_id, &event, epoch).await?;
      (None, 0)
    }
  };
  // The target's wake is armed under the locks: an elone or an archive of the target takes its lock, and an archived
  // session refuses a wake.
  // The place has already moved, so finish the source's cleanup even if the target wake fails.
  let wake_result = async {
    if moved_count > 0 {
      listener_move::cancel_wakes(handles, session_id, platform.wake_prefix()).await?;
      return listener_move::arm_wake(handles, session_id, &platform.wake_label()).await;
    }
    Ok(())
  }
  .await;
  drop(locks);

  if let Some(from) = &moved_from {
    listener_move::cancel_idle_wake(handles, from, name, platform.wake_prefix()).await?;
    if platform.holds_archive() {
      handles.tasks.completion.recheck_after_listener_left(from).await?;
    }
  }
  mark_sidebar_dirty(session_id);
  if let Some(from) = &moved_from {
    mark_sidebar_dirty(from);
  }
  wake_result?;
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
  release(handles, session_id, name, key, event_types::LISTENER_REMOVED, true)
    .await?
    .map(|withdrawn| json!({"withdrawn_messages": withdrawn}))
    .ok_or_else(not_held)
}

/// Take the place `key` of `platform` off `session_id`: the `listener_moved` record names the departure (`kind`), the
/// place's file goes, and what waited for a place that holds the archive completes. With `withdraw`, the place's
/// waiting messages stop being pending in the session, and the platform's wake is cancelled unless another place has a
/// waiting message. Returns the count of messages withdrawn, or None when the session does not hold the place.
pub async fn release(
  handles: &Arc<Handles>,
  session_id: &str,
  platform: &str,
  key: &str,
  kind: &'static str,
  withdraw: bool,
) -> Result<Option<usize>, ThreadReplyError> {
  let store = &handles.features.store;
  let hook = listener_hook(&handles.features, platform)?;
  let home = home_of(&handles.features)?;
  let place_lock = store.place_locks([(platform, key)]).await;
  let _ = listener_files::read_listener(&home, platform, key);
  // The departure record appends under the lock, which stamps its index from the live log.
  store.prime_aggregator(session_id).await?;
  let guard = store.control_lock().await;
  let Some(file) = listener_files::read_listener(&home, platform, key)?
    .filter(|file| file.session_id == session_id)
  else {
    return Ok(None);
  };
  let waiting = if withdraw {
    withdrawn_inputs_of_place(handles, session_id, platform, key)?
  } else {
    Vec::new()
  };
  let inputs = store.hold_inputs(&waiting)?;
  let count = inputs.ids.len();
  let departure = Departure {
    platform: platform.to_string(),
    key: key.to_string(),
    label: file.label.clone(),
    scope: hook.scope_of_key(key).to_string(),
    file,
    kind,
    to: None,
    inputs,
  };
  listener_move::settle(handles, guard, &[departure]).await?;
  drop(place_lock);
  if withdraw {
    listener_move::cancel_idle_wake(handles, session_id, platform, hook.wake_prefix()).await?;
  }
  mark_sidebar_dirty(session_id);
  if hook.holds_archive() {
    handles.tasks.completion.recheck_after_listener_left(session_id).await?;
  }
  Ok(Some(count))
}
