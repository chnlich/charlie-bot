//! The arrival of a chat message in the session that listens to its place.
//!
//! A message lands in the listener file of its thread when one exists, else in the file of its channel (`resolve`). The
//! store takes the message under the store's control lock: it checks that the file still names the same session,
//! appends the message as an `agent_message` input, and moves the read point to it (`land`). A thread's read point
//! lives in its file, so the lookup and the store never interleave with a move or a removal of the listener.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_registry::FeatureContext;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::{ChatEvent, CompactValue, control_events};
use serde_json::{Map, Value, json};

use crate::listener::place::ListenerPlace;
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};
use crate::thread_message::ThreadMessage;

/// The label a session's listener file carries: the session's group, or its name when the group is empty.
pub fn listener_label(meta: &SessionMetadata) -> String {
  meta.group.as_deref().filter(|group| !group.is_empty()).unwrap_or(&meta.name).to_string()
}

/// The profile home the listener files live under.
pub fn home_of(features: &FeatureContext) -> Result<PathBuf, ThreadReplyError> {
  Ok(features.config.get().map_err(ThreadReplyError::failure)?.charliebot_home.clone())
}

/// The listener file key and the read-point key of the thread `origin` names on `platform`.
fn thread_place(platform: &ThreadPlatform, origin: &Value) -> Result<(String, String), ThreadReplyError> {
  let place: &ListenerPlace = &platform.listener;
  let key = (place.key_of)(origin)
    .ok_or_else(|| ThreadReplyError::failure(format!("the {} origin carries no thread key", platform.name)))?;
  let thread = (place.thread_of)(origin)
    .ok_or_else(|| ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name)))?;
  Ok((key, thread))
}

/// Where a message lands: the listener file that receives it and the read-point key it moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
  /// The session that listens to the place.
  pub session_id: String,
  /// The listener file key: the thread's key for a thread's own listener, the channel's key for a channel's.
  pub key: String,
  /// The read-point key the message moves: the thread id, or `""` for a channel's top-level post.
  pub read_key: String,
  /// Whether the file is the thread's own listener, rather than its channel's.
  pub thread: bool,
}

/// The listener a message reaches, read without the store's lock: the thread's file first, then the channel's. A reply
/// reaches a channel's file under its thread's read point; a top-level post under the channel's `""` read point.
pub fn resolve(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
  is_reply: bool,
) -> Result<Option<Target>, ThreadReplyError> {
  let home = home_of(features)?;
  let (thread_key, thread) = thread_place(platform, origin)?;
  if let Some(file) = listener_files::read_listener(&home, platform.name, &thread_key)? {
    return Ok(Some(Target { session_id: file.session_id, key: thread_key, read_key: thread, thread: true }));
  }
  let channel_key = (platform.listener.channel_key_of)(origin)
    .ok_or_else(|| ThreadReplyError::failure(format!("the {} origin carries no channel key", platform.name)))?;
  let Some(file) = listener_files::read_listener(&home, platform.name, &channel_key)? else {
    return Ok(None);
  };
  let read_key = if is_reply { thread } else { String::new() };
  Ok(Some(Target { session_id: file.session_id, key: channel_key, read_key, thread: false }))
}

/// The thread target of a thread's own listener file that names `session_id`, or None when that file names another
/// session or no file exists.
pub fn thread_target(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
  session_id: &str,
) -> Result<Option<Target>, ThreadReplyError> {
  let (key, thread) = thread_place(platform, origin)?;
  let file = listener_files::read_listener(&home_of(features)?, platform.name, &key)?;
  Ok(file.filter(|file| file.session_id == session_id).map(|file| Target {
    session_id: file.session_id,
    key,
    read_key: thread,
    thread: true,
  }))
}

/// The read point of the thread `origin` names: the newest message id stored into the session that listens to it.
/// None when the thread has no listener file or its read point is unset.
pub fn read_point(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<Option<String>, ThreadReplyError> {
  let (key, thread) = thread_place(platform, origin)?;
  let file = listener_files::read_listener(&home_of(features)?, platform.name, &key)?;
  Ok(file.and_then(|file| file.read_points.get(&thread).cloned()))
}

/// The read point of a listener target: its file's read point under the target's read key.
pub fn read_point_of(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  target: &Target,
) -> Result<Option<String>, ThreadReplyError> {
  let file = listener_files::read_listener(&home_of(features)?, platform.name, &target.key)?;
  Ok(file.and_then(|file| file.read_points.get(&target.read_key).cloned()))
}

/// The origin of the thread `session_id` listens to on the platform, read from its listener file: the thread a session
/// attached without an origin answers in. None when the session listens to no thread of the platform.
pub fn listened_origin(
  platform: &ThreadPlatform,
  home: &std::path::Path,
  session_id: &str,
) -> anyhow::Result<Option<Value>> {
  let Some((key, _)) = listener_files::listener_of_session(home, platform.name, session_id)? else {
    return Ok(None);
  };
  Ok((platform.listener.origin_of_key)(&key))
}

/// Whether the session listens to the thread `origin` names.
pub fn listened_by(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
  session_id: &str,
) -> Result<bool, ThreadReplyError> {
  let (key, _) = thread_place(platform, origin)?;
  let file = listener_files::read_listener(&home_of(features)?, platform.name, &key)?;
  Ok(file.is_some_and(|file| file.session_id == session_id))
}

/// Move the thread's read point to `to` when the session listens to the thread and `to` is newer (the ack's write).
pub async fn advance_read_point(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
  session_id: &str,
  to: &str,
) -> Result<(), ThreadReplyError> {
  let (key, thread) = thread_place(platform, origin)?;
  let home = home_of(features)?;
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))?;
  let guard = features.store.control_lock().await;
  let mut file = match listener_files::read_listener(&home, platform.name, &key)? {
    // A thread nobody listens to is claimed by the session that names it: its first read starts the listener.
    None => {
      ListenerFile { session_id: session_id.to_string(), label: listener_label(&meta), read_points: BTreeMap::new() }
    }
    Some(file) if file.session_id == session_id => file,
    Some(_) => {
      return Err(ThreadReplyError::refused(
        StatusCode::CONFLICT,
        format!("Session no longer listens to this {} thread", platform.display_name),
      ));
    }
  };
  if file.read_points.get(&thread).is_none_or(|point| platform.id_key.key(point) < platform.id_key.key(to)) {
    file.read_points.insert(thread, to.to_string());
    listener_files::write_listener(&home, platform.name, &key, &file, &guard)?;
  }
  Ok(())
}

/// The stored arrival of message `id` in the session's chat log, when the session has taken it.
pub fn stored_arrival(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  id: &str,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  let events = features.store.load_chat_events_sync(session_id)?;
  Ok(events.into_iter().find(|event| event.to_value()[platform.name]["message_id"].as_str() == Some(id)))
}

/// Whether message id `id` sorts strictly after `point` under the platform's id ordering.
pub fn id_after(platform: &ThreadPlatform, id: &str, point: &str) -> bool {
  platform.id_key.key(id) > platform.id_key.key(point)
}

/// The summon's listener step, under the control lock (`consume_mention`): a thread nobody listens to starts listening
/// in `session_id` at the mention, and a listener of this session moves its read point to the mention when that is
/// newer. A thread that another session listens to keeps that listener; the mention is still answered in this session.
pub async fn claim_thread_for_mention(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  origin: &Value,
  label: &str,
  mention_id: &str,
) -> Result<(), ThreadReplyError> {
  let (key, thread) = thread_place(platform, origin)?;
  let home = home_of(features)?;
  let guard = features.store.control_lock().await;
  // One place per session: a session that already listens to another place answers this mention in its thread without
  // taking the thread, so the thread stays unlistened and the session's own place is unchanged.
  if let Some((held, _)) = listener_files::listener_of_session(&home, platform.name, session_id)?
    && held != key
  {
    return Ok(());
  }
  let mut file = listener_files::read_listener(&home, platform.name, &key)?.unwrap_or_else(|| ListenerFile {
    session_id: session_id.to_string(),
    label: label.to_string(),
    read_points: Default::default(),
  });
  if file.session_id != session_id {
    return Ok(());
  }
  let advanced =
    file.read_points.get(&thread).is_none_or(|point| platform.id_key.key(point) < platform.id_key.key(mention_id));
  if advanced {
    file.read_points.insert(thread, mention_id.to_string());
    listener_files::write_listener(&home, platform.name, &key, &file, &guard)?;
  }
  Ok(())
}

/// Land one message in the listener `target` names. Under the control lock the file must still name the session and the
/// message must sort above the read point; then the message is appended as an input and the read point moves to it. The
/// session's own posts move the read point but are not stored. Returns the appended event, or None when nothing was
/// stored.
pub async fn land(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  target: &Target,
  origin: &Value,
  message: &ThreadMessage,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  let platform = adapter.platform();
  let home = home_of(features)?;
  let epoch = features.store.prime_aggregator(&target.session_id).await?;
  let stored = {
    let guard = features.store.control_lock().await;
    let Some(mut file) = listener_files::read_listener(&home, platform.name, &target.key)? else {
      return Ok(None);
    };
    if file.session_id != target.session_id {
      return Ok(None);
    }
    let newer = file.read_points.get(&target.read_key).is_none_or(|point| id_after(platform, &message.id, point));
    if !newer {
      return Ok(None);
    }
    let own_post = adapter.own_post_session(message)?.as_deref() == Some(target.session_id.as_str());
    let stored = if own_post {
      None
    } else {
      let event = arrival_event(adapter.as_ref(), origin, &target.session_id, message);
      let event_id = event.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
      let held = features
        .store
        .load_all_facts_view_sync(&target.session_id)?
        .iter()
        .any(|held| held.get("id").and_then(CompactValue::as_str) == Some(event_id.as_str()));
      if held { None } else { Some(features.store.append_chat_event(&target.session_id, event).await?) }
    };
    file.read_points.insert(target.read_key.clone(), message.id.clone());
    listener_files::write_listener(&home, platform.name, &target.key, &file, &guard)?;
    stored
  };
  if let Some(event) = &stored {
    features.store.announce_appended_event(&target.session_id, event, epoch).await?;
  }
  Ok(stored)
}

/// Store the messages of one thread that sit above its read point into the session that listens to it, one `land` each,
/// in message order. Returns the events appended. A thread that the session does not listen to stores nothing.
pub async fn store_messages(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  origin: &Value,
  messages: &[ThreadMessage],
) -> Result<Vec<ChatEvent>, ThreadReplyError> {
  let Some(target) = thread_target(features, adapter.platform(), origin, session_id)? else {
    return Ok(Vec::new());
  };
  let mut appended = Vec::new();
  for message in messages {
    if let Some(event) = land(adapter, features, &target, origin, message).await? {
      appended.push(event);
    }
  }
  Ok(appended)
}

/// The key of a platform block that names the platform user id of the message's author. The turn rule reads it: a block
/// without it, or with another id than the operator's, is not the operator's input.
pub const SENDER_USER_ID: &str = "sender_user_id";

/// The key of a platform block that names the bot account that wrote the message. The turn rule reads a block with it
/// as a bot's post, whatever sender it names; a block with neither this key nor an operator's sender is a person's.
pub const BOT_ID: &str = "bot_id";

/// The platform block of a summon input: the summon's block with the sender's id under `SENDER_USER_ID`.
pub fn summon_block(block: &Value, user: Option<&str>) -> Value {
  let mut block = block.clone();
  if let (Some(object), Some(user)) = (block.as_object_mut(), user) {
    object.insert(SENDER_USER_ID.to_string(), json!(user));
  }
  block
}

/// The `agent_message` input a thread message stores as: its text under the author's name, and the platform block that
/// names the place and the message. The event id derives from the message id, so storing the message twice keeps one.
fn arrival_event(adapter: &dyn ThreadAdapter, origin: &Value, session_id: &str, message: &ThreadMessage) -> Value {
  let platform = adapter.platform();
  let request_id = format!("{}-arrival:{}", platform.name, message.id);
  let content = match message.user.as_deref() {
    Some(user) => format!("{user}: {}", message.text),
    None => message.text.clone(),
  };
  let mut block: Map<String, Value> = adapter.address_of(origin).as_object().cloned().unwrap_or_default();
  block.insert(format!("message_{}", platform.id_label), json!(message.id));
  // The platform id under a fixed key: a wake of moved messages takes its floor from it.
  block.insert("message_id".to_string(), json!(message.id));
  if let Some(key) = (platform.listener.key_of)(origin) {
    block.insert("place".to_string(), json!(key));
  }
  if let Some(user) = &message.user {
    block.insert(SENDER_USER_ID.to_string(), json!(user));
  }
  if let Some(bot) = &message.bot_id {
    block.insert(BOT_ID.to_string(), json!(bot));
  }
  let event_id = control_events::stable_request_event_id(session_id, &request_id);
  // The block sits under the platform's name at the event's top level, where a summon input carries it too.
  control_events::build_control_event(
    event_types::AGENT_MESSAGE,
    control_events::ACTOR_AGENT,
    session_id,
    Some(&event_id),
    Some(UtcDateTime::now()),
    [
      ("content".to_string(), Value::String(content)),
      (event_types::REQUEST_ID.to_string(), Value::String(request_id)),
      (platform.name.to_string(), Value::Object(block)),
    ],
  )
}
