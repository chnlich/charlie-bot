//! The operator's direct-message place: the one-to-one chat between the bot and the operator. A session with no
//! listened place and no origin thread opens it through `slack reply`-style sends (`open_operator_dm` on the
//! adapter), registers the root message's thread as its listened place (`register`), and the operator's replies then
//! land like any listened message. An operator message that resolves to no place gets one fixed answer
//! (`answer_unreceived`); one whose thread root is a session's post completes that session's pending registration
//! instead, so an answer between the post and the registration still reaches it. An archived session reopens for the
//! operator's message in its operator-DM place (`takes_reopen`, `land_reopened`), the `@` path's steps.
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
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::sidebar_state::mark_sidebar_dirty;
use serde_json::{Value, json};

use crate::listener::arrival::{self, Target};
use crate::listener::backfill;
use crate::listener::operator_dm_place::{is_operator_dm_place, is_operator_message};
use crate::listener::reopen::{catch_up_reopened, reopen_if_archived};
use crate::listener::reply::ReplyTarget;
use crate::reply_event::reply_receipt;
use crate::session_lock::session_lock_for;
use crate::thread_base::{
  OperatorDm, ThreadAdapter, ThreadPlatform, ThreadReplyError, archived_for_follow,
  arm_follow_trigger,
};
use crate::thread_message::ThreadMessage;

/// The one fixed answer an operator message in the operator DM gets when no session received it.
pub const UNRECEIVED_ANSWER: &str =
  "No session received this. Reply to the message you are answering.";

/// The session mark the no-receiver answer's post carries: no session posted it.
const UNRECEIVED_SESSION: &str = "";

/// Register the operator-DM thread `dm` opened as `session_id`'s listened place: the listener file with its read
/// point at the root message, and the attach event the session's log shows. A session that already listens to this
/// place answers the same target again (a retried or completed registration); one that holds another place, or a
/// place another session holds, is refused. Returns the target the place reads as.
pub async fn register(
  handles: &Arc<Handles>,
  platform: &ThreadPlatform,
  session_id: &str,
  dm: &OperatorDm,
) -> Result<Target, ThreadReplyError> {
  let features = &handles.features;
  let home = arrival::home_of(features)?;
  let key = (platform.listener.key_of)(&dm.origin).ok_or_else(|| {
    ThreadReplyError::failure(format!(
      "the {} direct-message origin carries no thread key",
      platform.name
    ))
  })?;
  let read_key = (platform.listener.thread_of)(&dm.origin).ok_or_else(|| {
    ThreadReplyError::failure(format!(
      "the {} direct-message origin carries no thread id",
      platform.name
    ))
  })?;
  let target = Target {
    session_id: session_id.to_string(),
    key: key.clone(),
    read_key: read_key.clone(),
    thread: true,
  };
  let epoch = features.store.prime_aggregator(session_id).await?;
  let guard = features.store.control_lock().await;
  if let Some((held, _)) = listener_files::listener_of_session(&home, platform.name, session_id)? {
    if held == key {
      return Ok(target);
    }
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("Session already listens to another {} place", platform.display_name),
    ));
  }
  if let Some(file) = listener_files::read_listener(&home, platform.name, &key)?
    && file.session_id != session_id
  {
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("Another session already listens to this {} place", platform.display_name),
    ));
  }
  let label = dm_label(platform.display_name);
  let file = ListenerFile {
    session_id: session_id.to_string(),
    label: label.clone(),
    read_points: BTreeMap::from([(read_key, dm.root_id.clone())]),
  };
  listener_files::write_listener(&home, platform.name, &key, &file, &guard)?;
  let record = listener_record(event_types::LISTENER_ATTACHED, &label);
  let event = features.store.append_chat_event(session_id, record).await?;
  features.store.announce_appended_event(session_id, &event, epoch).await?;
  drop(guard);
  mark_sidebar_dirty(session_id);
  Ok(target)
}

/// The direct message a reply started: its place is registered, and every failure of the rest of the reply names it
/// (`name_in`) unless the reply took the message back (`withdraw`).
pub struct StartedDm {
  platform: &'static str,
  display_name: &'static str,
  location: Value,
  key: String,
  withdrawn: bool,
}

impl StartedDm {
  /// The error of a step that failed after the start: it says where the message is. A withdrawn message is nowhere, and
  /// its error stays as it is.
  pub fn name_in(&self, error: ThreadReplyError) -> ThreadReplyError {
    if self.withdrawn {
      return error;
    }
    ThreadReplyError::refused(
      error.status,
      format!(
        "the {} direct message posted at {} and its place stays registered, but a later step failed: {error}",
        self.display_name, self.location
      ),
    )
  }

  /// Drop the place of a start whose first message is deleted, so the session's next reply starts a new direct message.
  /// Messages the session already took from the place stay with it: they are the operator's words.
  pub async fn withdraw(
    &mut self,
    handles: &Arc<Handles>,
    session_id: &str,
  ) -> Result<(), ThreadReplyError> {
    let features = &handles.features;
    let home = arrival::home_of(features)?;
    let epoch = features.store.prime_aggregator(session_id).await?;
    let guard = features.store.control_lock().await;
    let label = dm_label(self.display_name);
    listener_files::remove_listener(&home, self.platform, &self.key, &guard)?;
    self.withdrawn = true;
    let record = listener_record(event_types::LISTENER_REMOVED, &label);
    let event = features.store.append_chat_event(session_id, record).await?;
    features.store.announce_appended_event(session_id, &event, epoch).await?;
    drop(guard);
    mark_sidebar_dirty(session_id);
    Ok(())
  }
}

fn dm_label(display_name: &str) -> String {
  format!("{display_name} DM with operator")
}

fn listener_record(kind: &str, label: &str) -> Value {
  json!({
    "type": event_types::SYSTEM,
    "subtype": event_types::LISTENER_SUBTYPE,
    event_types::LISTENER_KIND: kind,
    event_types::LISTENER_LABEL: label,
    event_types::LISTENER_SCOPE: "thread",
  })
}

/// What a place-less reply start needs beyond the adapter and handles.
pub struct ReplyStart<'a> {
  pub session_id: &'a str,
  pub text: &'a str,
  pub first_body: &'a str,
  pub first_key: &'a str,
  pub request_id: Option<&'a str>,
  pub agent_session: Option<&'a str>,
  pub operator_only_links: &'a [String],
}

/// Start the reply of a session whose `reply_target` names no place and no origin thread. A replayed keyed send
/// leaves `reply_target` alone and returns its stored receipt for the caller to answer with; an agent caller may
/// open the place only for its own session; otherwise the platform's operator direct-message place opens with
/// `first_body` as the thread's root (`first_key` marks the post — the keyed post of the first chunk finds that root
/// again instead of posting twice), `reply_target` becomes the opened place, and the place registers as the
/// session's listener before the rest of the reply posts into it. A platform with no such place refuses with the
/// no-thread 409. `started` receives the direct message once its place is registered.
pub async fn start_place(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  platform: &ThreadPlatform,
  reply_target: &mut ReplyTarget,
  started: &mut Option<StartedDm>,
  start: &ReplyStart<'_>,
) -> Result<Option<Value>, ThreadReplyError> {
  let ReplyStart {
    session_id,
    text,
    first_body,
    first_key,
    request_id,
    agent_session,
    operator_only_links,
  } = *start;
  let features = &handles.features;
  if let Some(request_id) = request_id
    && let Some(receipt) =
      replayed_receipt(features, session_id, request_id, platform, text, operator_only_links)
        .await?
  {
    return Ok(Some(receipt));
  }
  if let Some(agent) = agent_session
    && agent != session_id
  {
    return Err(ThreadReplyError::refused(
      StatusCode::FORBIDDEN,
      "an agent may open a direct message only for its own session",
    ));
  }
  let Some(dm) = adapter.open_operator_dm(first_body, first_key, session_id).await? else {
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("Session has no {} thread", platform.display_name),
    ));
  };
  let location = adapter.log_fields(&adapter.address_of(&dm.origin));
  let listener = register(handles, platform, session_id, &dm).await.map_err(|error| {
    ThreadReplyError::refused(
      error.status,
      format!(
        "the {} direct message posted at {location} but its listener registration failed: {error}; the rest of the reply was not posted",
        platform.display_name
      ),
    )
  })?;
  *started = Some(StartedDm {
    platform: platform.name,
    display_name: platform.display_name,
    location,
    key: listener.key.clone(),
    withdrawn: false,
  });
  *reply_target = ReplyTarget { origin: dm.origin, listener: Some(listener) };
  Ok(None)
}

/// The receipt of a send `request_id` already persisted on the session, when the log holds it: a replayed keyed send
/// returns it instead of posting again. `operator_only_links` fills the readback's note.
async fn replayed_receipt(
  features: &FeatureContext,
  session_id: &str,
  request_id: &str,
  platform: &ThreadPlatform,
  text: &str,
  operator_only_links: &[String],
) -> Result<Option<Value>, ThreadReplyError> {
  let event_id = charliebot_store::control_events::stable_request_event_id(session_id, request_id);
  let events = features.store.load_all_facts_view_sync(session_id)?;
  let existing = charliebot_store::control_events::replay_request_event(
    events.iter(),
    &event_id,
    request_id,
    platform.reply_event_type,
    text,
    None,
  )?;
  Ok(existing.map(|event| reply_receipt(&event, operator_only_links, platform)))
}

/// Whether `message` takes the archived-session reopen of its operator-DM place: the sender is the operator and the
/// session is archived. Every other place and every other sender keeps the archived skip.
pub async fn takes_reopen(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &FeatureContext,
  target: &Target,
  origin: &serde_json::Value,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  let platform = adapter.platform();
  if !is_operator_message(features, platform.name, message)? {
    return Ok(false);
  }
  if !is_operator_dm_place(adapter, origin).await? {
    return Ok(false);
  }
  let Some(meta) = features.store.get_session(&target.session_id).await? else {
    return Ok(false);
  };
  archived_for_follow(features, &meta).await
}

/// Land one operator message into its registered operator-DM place after `takes_reopen` answered true: the session
/// reopens as the `@` path reopens it (archived ancestors included, archive mode kept) and its listened places catch
/// up first so no message below the moved read point is lost — the catch-up lands the message too when the place
/// holds it, so it is then read from the log; a message the catch-up missed takes the ordinary land. A session that
/// reopened itself in between still lands through the ordinary path. Returns the session when the message was stored.
pub async fn land_reopened(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &serde_json::Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  let request_id = format!("{}-dm:{}", platform.name, message.id);
  let stored = if reopen_if_archived(handles, session_id, &request_id, false).await? {
    catch_up_reopened(handles, platform, session_id).await?;
    match arrival::stored_arrival(features, platform, session_id, &message.id)? {
      stored @ Some(_) => stored,
      // The catch-up did not hold the message (a platform whose reopen reads nothing of the place, or a read that
      // raced the post): it takes the ordinary land below the moved read points.
      None => backfill::land_taken(adapter, features, target, origin, message).await?,
    }
  } else {
    backfill::land_taken(adapter, features, target, origin, message).await?
  };
  if stored.is_none() {
    return Ok(None);
  }
  let log_fields = adapter.log_fields(&adapter.address_of(origin));
  arm_follow_trigger(platform, handles, session_id, &log_fields).await?;
  Ok(Some(session_id.to_string()))
}

/// The no-receiver path of an operator message in the operator DM that resolves to no place. A thread whose root is
/// a session's post belongs to that session's pending DM start: the registration completes and the message lands, so
/// an answer between the post and the registration still reaches the session — the session answers when it did. Any
/// other operator message gets one fixed answer in its thread, once per message however often the event is
/// redelivered. Messages from other people and from any bot get nothing, and a place that is not the operator DM is
/// left to the caller's usual path.
pub async fn answer_unreceived(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  origin: &serde_json::Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  if !is_operator_message(features, platform.name, message)? {
    return Ok(None);
  }
  if !is_operator_dm_place(adapter, origin).await? {
    return Ok(None);
  }
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let messages = adapter.read_thread(origin, &config).await.map_err(ThreadReplyError::failure)?;
  let mut messages = messages;
  if let Some((_, session_id)) = pending_dm(adapter, features, origin, &messages).await? {
    // A reply command holds this lock while it can still take its root back, so the thread is read again under it.
    let guard = session_lock_for(&session_id).lock_owned().await;
    messages = adapter.read_thread(origin, &config).await.map_err(ThreadReplyError::failure)?;
    if let Some((dm, session_id)) = pending_dm(adapter, features, origin, &messages).await? {
      let target = register(handles, platform, &session_id, &dm).await?;
      drop(guard);
      return take_pending(adapter, handles, &target, origin, message).await;
    }
  }
  let address = adapter.address_of(origin);
  let post_key = format!("{}-unreceived:{}", platform.name, message.id);
  if adapter
    .find_own_post_by_key(&address, &post_key, UNRECEIVED_ANSWER, "", Some(&messages))
    .await?
  {
    return Ok(None);
  }
  adapter.post(&address, UNRECEIVED_ANSWER, &post_key, UNRECEIVED_SESSION).await?;
  Ok(None)
}

/// The DM start `message` completes, when its thread's root message is a session's post: the place and the session
/// that posted the root. None when the root names no session or the session is gone.
async fn pending_dm(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  origin: &serde_json::Value,
  messages: &[ThreadMessage],
) -> Result<Option<(OperatorDm, String)>, ThreadReplyError> {
  let platform = adapter.platform();
  let Some(thread_id) = (platform.listener.thread_of)(origin) else {
    return Ok(None);
  };
  let bare = platform.id_key.bare(&thread_id);
  let Some(root) = messages.iter().find(|message| platform.id_key.bare(&message.id) == bare) else {
    return Ok(None);
  };
  let Some(session_id) = adapter.own_post_session(root)? else {
    return Ok(None);
  };
  if features.store.get_session(&session_id).await?.is_none() {
    return Ok(None);
  }
  // A session that has moved to another place is not waiting on this start.
  let home = arrival::home_of(features)?;
  let key = (platform.listener.key_of)(origin);
  if let Some((held, _)) = listener_files::listener_of_session(&home, platform.name, &session_id)?
    && Some(&held) != key.as_ref()
  {
    return Ok(None);
  }
  Ok(Some((OperatorDm { origin: origin.clone(), root_id: root.id.clone() }, session_id)))
}

/// Land `message` into the place `target` of a DM start just completed for the reply command, with the same take a
/// resolved arrival gets. The session answers when the message stored.
async fn take_pending(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &serde_json::Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  if takes_reopen(adapter, features, target, origin, message).await? {
    return land_reopened(adapter, handles, target, origin, message).await;
  }
  if backfill::land_taken(adapter, features, target, origin, message).await?.is_some() {
    let log_fields = adapter.log_fields(&adapter.address_of(origin));
    arm_follow_trigger(platform, handles, session_id, &log_fields).await?;
    return Ok(Some(session_id.to_string()));
  }
  Ok(None)
}
