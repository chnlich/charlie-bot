//! The places a reply opens with a new top-level message, and the operator's direct-message place. A session with no
//! listened place and no origin thread opens the one-to-one chat between the bot and the operator through `slack
//! reply`-style sends; a reply that names a group opens a new message in that group's main chat (`start_place`). Either
//! registers the root message's thread as the session's listened place (`register`), and the replies there then land
//! like any listened message. `operator_dm_unreceived` takes an operator message that resolves to no place. An archived
//! session reopens for the operator's message in its operator-DM place or its own thread (`reopen_for_operator`), the
//! `@` path's steps.
//!
//! The listener file keeps the platform's ordinary thread key — the DM channel id sits in the channel position — so
//! the place is recognisable from the stored key alone (`ChannelDriver::operator_dm_key`), which the pending-wake
//! check reads without a platform call.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::ControlGuard;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use serde_json::{Value, json};

use crate::listener::arrival::{self, Target};
use crate::listener::own_thread;
use crate::listener::reopen::reopen_if_archived;
use crate::listener::reply::ReplyTarget;
use crate::listener::sender_role::SenderRole;
use crate::thread_base::{
  OpenedPlace, ThreadAdapter, ThreadPlatform, ThreadReplyError, archived_for_follow,
  arm_follow_trigger,
};
use crate::thread_message::ThreadMessage;

/// Register the thread `opened` started as `session_id`'s listened place: the listener file under the place's label
/// with its read point at the root message, and the attach event the session's log shows. A session that already
/// listens to this place answers the same target again (a retried or completed registration); a place another session
/// holds is refused. The session's other places are untouched. Returns the target the place reads as.
pub async fn register(
  handles: &Arc<Handles>,
  platform: &ThreadPlatform,
  session_id: &str,
  opened: &OpenedPlace,
) -> Result<Target, ThreadReplyError> {
  let features = &handles.features;
  let home = arrival::home_of(features)?;
  let (key, read_key) = arrival::thread_place(platform, &opened.origin)?;
  let target =
    Target { session_id: session_id.to_string(), key, read_key: read_key.clone(), thread: true };
  let epoch = features.store.prime_aggregator(session_id).await?;
  let _place = features.store.place_locks([(platform.name, target.key.as_str())]).await;
  let guard = features.store.control_lock().await;
  if let Some(file) = listener_files::read_listener(&home, platform.name, &target.key)? {
    if file.session_id == session_id {
      return Ok(target);
    }
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("Another session already listens to this {} place", platform.display_name),
    ));
  }
  let file = ListenerFile {
    session_id: session_id.to_string(),
    label: opened.label.clone(),
    read_points: BTreeMap::from([(read_key, opened.root_id.clone())]),
  };
  listener_files::write_listener(&home, platform.name, &target.key, &file, &guard)?;
  let kind = event_types::LISTENER_ATTACHED;
  record_place(features, guard, session_id, epoch, kind, &opened.label).await?;
  Ok(target)
}

/// Append the event that names what became of the session's opened place `label` (`kind`), release the control lock
/// and announce the event.
async fn record_place(
  features: &FeatureContext,
  guard: ControlGuard,
  session_id: &str,
  epoch: u64,
  kind: &str,
  label: &str,
) -> Result<(), ThreadReplyError> {
  let record = json!({
    "type": event_types::SYSTEM,
    "subtype": event_types::LISTENER_SUBTYPE,
    event_types::LISTENER_KIND: kind,
    event_types::LISTENER_LABEL: label,
    event_types::LISTENER_SCOPE: "thread",
  });
  let event = features.store.append_chat_event_locked(&guard, session_id, record)?;
  guard.release().await?;
  features.store.announce_appended_event(session_id, &event, epoch).await?;
  mark_sidebar_dirty(session_id);
  Ok(())
}

/// The place a reply started with a new message, with its registered listener. Every failure of the rest of the reply
/// names the message (`name_in`) until the reply takes the message back (`withdraw`).
pub struct StartedPlace {
  place: Target,
  location: Value,
  label: String,
}

impl StartedPlace {
  /// The error of a step that failed after the start: it says where the message is.
  pub fn name_in(&self, platform: &ThreadPlatform, error: ThreadReplyError) -> ThreadReplyError {
    ThreadReplyError::refused(
      error.status,
      format!(
        "the {} message that opened {} posted at {} and its place stays registered, but a later step failed: {error}",
        platform.display_name, self.label, self.location
      ),
    )
  }

  /// Drop the place of a start whose first message is deleted, so the session's next reply starts a new message.
  /// Messages the session already took from the place stay with it: they are the other people's words.
  pub async fn withdraw(
    self,
    handles: &Arc<Handles>,
    platform: &ThreadPlatform,
  ) -> Result<(), ThreadReplyError> {
    let features = &handles.features;
    let home = arrival::home_of(features)?;
    let session_id = &self.place.session_id;
    let epoch = features.store.prime_aggregator(session_id).await?;
    let _place = features.store.place_locks([(platform.name, self.place.key.as_str())]).await;
    let guard = features.store.control_lock().await;
    listener_files::remove_listener(&home, platform.name, &self.place.key, &guard)?;
    let kind = event_types::LISTENER_REMOVED;
    record_place(features, guard, session_id, epoch, kind, &self.label).await
  }
}

/// Start a reply with a new top-level message whose thread becomes a listened place of the session: with `chat`, a new
/// message in the main chat of that group; without it, the operator's direct-message place, for a session that has no
/// place and no origin thread. `first_body` is the thread's root, posted under `first_key`, and the place registers as
/// the session's listener before the rest of the reply posts into it. A platform with no operator direct-message place
/// refuses the latter with the no-thread 409. Returns the reply's target and the place it started.
pub async fn start_place(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  chat: Option<&str>,
  first_body: &str,
  first_key: &str,
) -> Result<(ReplyTarget, StartedPlace), ThreadReplyError> {
  let platform = adapter.platform();
  let opened = match chat {
    Some(chat) => adapter.open_group_message(chat, first_body, first_key, session_id).await?,
    None => {
      adapter.open_operator_dm(first_body, first_key, session_id).await?.ok_or_else(|| {
        ThreadReplyError::refused(
          StatusCode::CONFLICT,
          format!("Session has no {} thread", platform.display_name),
        )
      })?
    }
  };
  let location = adapter.log_fields(&adapter.address_of(&opened.origin));
  let place = register(handles, platform, session_id, &opened).await.map_err(|error| {
    ThreadReplyError::refused(
      error.status,
      format!(
        "the {} message that opens {} posted at {location} but its listener registration failed: {error}; the rest of the reply was not posted",
        platform.display_name, opened.label
      ),
    )
  })?;
  let target = ReplyTarget { origin: opened.origin, listener: Some(place.clone()) };
  Ok((target, StartedPlace { place, location, label: opened.label }))
}

/// Reopen the archived session of `target` for `message` when the operator wrote it and the place is the operator DM
/// or the session's own thread (`own_thread`); everything else keeps the archived skip. The session reopens as the `@`
/// path reopens it (archived ancestors included, archive mode kept) and its listened places catch up first, so no
/// message below the moved read point is lost. Returns the session when the catch-up stored the message too, which
/// arms its wake. None leaves the message to the ordinary land: nothing reopened, or the catch-up did not hold it (a
/// platform whose reopen reads nothing of the place, or a read that raced the post).
pub async fn reopen_for_operator(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  if arrival::sender_role(features, platform, message)? != SenderRole::Operator {
    return Ok(None);
  }
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(None);
  };
  let has_moved = || arrival::has_moved(features, platform, origin, target);
  if !archived_for_follow(features, &meta).await? || has_moved()? {
    return Ok(None);
  }
  let address = adapter.address_of(origin);
  if !target.thread
    && !adapter.is_operator_dm(&address).await?
    && !own_thread::is_own_thread(adapter, features, target, origin, message).await?
  {
    return Ok(None);
  }
  let request_id = format!("{}-dm:{}", platform.name, message.id);
  if !reopen_if_archived(handles, session_id, &request_id, false, has_moved).await? {
    return Ok(None);
  }
  own_thread::catch_up_reopened(adapter, handles, target, origin, &request_id).await?;
  if arrival::stored_arrival(features, platform, session_id, &message.id)?.is_none() {
    return Ok(None);
  }
  arm_follow_trigger(platform, handles, session_id, &adapter.log_fields(&address)).await?;
  Ok(Some(session_id.to_string()))
}
