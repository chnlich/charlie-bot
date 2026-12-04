//! The arrival of a thread's messages in the session that listens to the thread.
//!
//! A thread's listener file names one session and holds the thread's read point: the newest message id stored into
//! that session. A message arrives by storing it as an `agent_message` input of the session, under the store's control
//! lock, and the read point moves to it in the same lock, so the lookup and the store never interleave with a move or a
//! removal of the listener.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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

/// The origin of the thread `session_id` listens to on the platform, read from its listener file: the thread a session
/// attached without an origin answers in. None when the session listens to no thread of the platform.
pub fn listened_origin(platform: &ThreadPlatform, home: &Path, session_id: &str) -> anyhow::Result<Option<Value>> {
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

/// Store the messages of one thread that sit above its read point into the session that listens to it, under the store's
/// control lock. The read point moves to the newest stored message in the same lock. Returns the events appended, in
/// message order; a message the session already holds is not stored again. A thread that the session does not listen to
/// stores nothing.
pub async fn store_messages(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  origin: &Value,
  messages: &[ThreadMessage],
) -> Result<Vec<ChatEvent>, ThreadReplyError> {
  let platform = adapter.platform();
  let (key, thread) = thread_place(platform, origin)?;
  let home = home_of(features)?;
  let epoch = features.store.prime_aggregator(session_id).await?;
  let appended = {
    let guard = features.store.control_lock().await;
    let Some(mut file) = listener_files::read_listener(&home, platform.name, &key)? else {
      return Ok(Vec::new());
    };
    if file.session_id != session_id {
      return Ok(Vec::new());
    }
    let held: std::collections::HashSet<String> = features
      .store
      .load_all_facts_view_sync(session_id)?
      .iter()
      .filter_map(|event| event.get("id").and_then(CompactValue::as_str).map(str::to_string))
      .collect();
    let floor = file.read_points.get(&thread).cloned();
    let mut appended = Vec::new();
    let mut newest: Option<String> = None;
    for message in messages {
      if floor.as_deref().is_some_and(|floor| platform.id_key.key(&message.id) <= platform.id_key.key(floor)) {
        continue;
      }
      let event = arrival_event(adapter.as_ref(), origin, session_id, message);
      let event_id = event.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
      newest = Some(message.id.clone());
      if held.contains(&event_id) {
        continue;
      }
      appended.push(features.store.append_chat_event(session_id, event).await?);
    }
    if let Some(newest) = newest {
      file.read_points.insert(thread, newest);
      listener_files::write_listener(&home, platform.name, &key, &file, &guard)?;
    }
    appended
  };
  for event in &appended {
    features.store.announce_appended_event(session_id, event, epoch).await?;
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
