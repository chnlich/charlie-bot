//! Where a session's reply may go, and the freshness gate that holds a reply to one thread until the session has taken
//! every message that thread holds.
//!
//! A session answers the place it listens to: its thread, or, for a channel, the thread named by `--thread`. A session
//! that listens to no place answers the thread its `@` summoned it from. The gate reads the thread the reply goes to,
//! and refuses (412) while it holds a message that the session would take and has not stored, or has stored and no
//! round has claimed.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_registry::FeatureContext;
use charliebot_store::listener_files;
use charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::metadata::SessionMetadata;
use serde_json::{Map, Value, json};

use crate::listener::arrival::{self, BOT_ID, Target, id_after};
use crate::listener::backfill::{roster_gated, takes};
use crate::thread_base::{ThreadAdapter, ThreadDetail, ThreadPlatform, ThreadReplyError};
use crate::thread_event::ThreadEventData;
use crate::thread_message::ThreadMessage;

/// The most characters of a message a 412 names (`TEXT_PREVIEW_CHARS`).
const TEXT_PREVIEW_CHARS: usize = 200;

/// The thread a reply goes to, and the listener file of the session that names it (None when the session listens to no
/// place of that thread).
#[derive(Clone, Debug)]
pub struct ReplyTarget {
  /// The thread origin the reply posts into.
  pub origin: Value,
  /// The listener file the reply is read through, when the session holds one for the place.
  pub listener: Option<Target>,
}

/// The session and its stored origin field.
async fn session_and_origin(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
) -> Result<(SessionMetadata, Option<Value>), ThreadReplyError> {
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))?;
  let origin = meta.extra(platform.origin_field).filter(|origin| !origin.is_null()).cloned();
  Ok((meta, origin))
}

/// The reply target of `session_id`, given the thread the caller names (`--thread`). A thread listener answers its
/// thread; a channel listener needs the thread named; a session with no listener answers the thread it was summoned
/// from, unless another session listens to that thread now. A named thread that differs from the one the session
/// answers is refused, except the thread of the session's stored origin: a session that was summoned there answers it
/// even when its listener sits on another place (the summon authorization).
pub async fn reply_target(
  features: &Arc<FeatureContext>,
  platform: &ThreadPlatform,
  session_id: &str,
  thread: Option<&str>,
) -> Result<ReplyTarget, ThreadReplyError> {
  let (_, stored) = session_and_origin(features, platform, session_id).await?;
  let home = arrival::home_of(features)?;
  let held = listener_files::listener_of_session(&home, platform.name, session_id)?;
  // Summon authorization: a session that listens to another place still answers the thread its `@` came from, named
  // with `--thread`. Its stored origin is that thread, set at creation and never changed. A thread whose own place
  // another session holds now answers 409, as a removed listener does below.
  if let (Some(named), Some(origin)) = (thread, stored.as_ref())
    && (platform.listener.thread_of)(origin).as_deref() == Some(named)
  {
    let covered = held.as_ref().is_some_and(|(key, _)| {
      (platform.listener.key_of)(origin).as_deref() == Some(key.as_str())
        || (platform.listener.channel_key_of)(origin).as_deref() == Some(key.as_str())
    });
    if !covered {
      if let Some(key) = (platform.listener.key_of)(origin)
        && listener_files::read_listener(&home, platform.name, &key)?.is_some()
      {
        return Err(ThreadReplyError::refused(
          StatusCode::CONFLICT,
          format!("Session no longer listens to this {} thread", platform.display_name),
        ));
      }
      return Ok(ReplyTarget { origin: origin.clone(), listener: None });
    }
  }
  if let Some((key, _)) = held {
    if let Some(listened) = (platform.listener.origin_of_key)(&key) {
      let thread_id = (platform.listener.thread_of)(&listened)
        .ok_or_else(|| ThreadReplyError::failure(format!("the {} listener names no thread", platform.name)))?;
      reject_other_thread(thread, &thread_id, platform)?;
      let origin = stored.filter(|origin| (platform.listener.key_of)(origin).as_deref() == Some(key.as_str()));
      let origin = origin.unwrap_or(listened);
      let listener = Target { session_id: session_id.to_string(), key, read_key: thread_id, thread: true };
      return Ok(ReplyTarget { origin, listener: Some(listener) });
    }
    let thread = thread.ok_or_else(|| {
      ThreadReplyError::refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
          "this session listens to a whole {} channel: name the message to reply to with --thread",
          platform.display_name
        ),
      )
    })?;
    let origin = (platform.listener.thread_origin_in_channel)(&key, thread)
      .ok_or_else(|| ThreadReplyError::failure(format!("the {} listener key names no channel", platform.name)))?;
    let listener = Target { session_id: session_id.to_string(), key, read_key: thread.to_string(), thread: false };
    return Ok(ReplyTarget { origin, listener: Some(listener) });
  }
  let origin = stored.ok_or_else(|| {
    ThreadReplyError::refused(StatusCode::CONFLICT, format!("Session has no {} thread", platform.display_name))
  })?;
  let thread_id = (platform.listener.thread_of)(&origin)
    .ok_or_else(|| ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name)))?;
  reject_other_thread(thread, &thread_id, platform)?;
  let key = (platform.listener.key_of)(&origin)
    .ok_or_else(|| ThreadReplyError::failure(format!("the {} origin carries no thread key", platform.name)))?;
  if listener_files::read_listener(&home, platform.name, &key)?.is_some() {
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("Session no longer listens to this {} thread", platform.display_name),
    ));
  }
  Ok(ReplyTarget { origin, listener: None })
}

/// Refuse a named thread that is not the thread the session answers (422).
fn reject_other_thread(named: Option<&str>, answered: &str, platform: &ThreadPlatform) -> Result<(), ThreadReplyError> {
  match named {
    Some(named) if named != answered => Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("this session answers the {} thread {answered}; --thread names {named}", platform.display_name),
    )),
    _ => Ok(()),
  }
}

/// The message a reply answers, by the rule of `prompts/thread_reply_format.md` (Summons and replies): the `--thread`
/// message when the session listens to a whole channel, otherwise the newest message a person sent that the session
/// took from the thread. None when the session took no such message from it.
fn answered_message_id(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  meta: &SessionMetadata,
  reply: &ReplyTarget,
  thread_id: &str,
) -> Result<Option<String>, ThreadReplyError> {
  if reply.listener.as_ref().is_some_and(|listener| !listener.thread) {
    return Ok(Some(thread_id.to_string()));
  }
  newest_person_stored_in_thread(features, platform, meta, thread_id)
}

/// Refuse the reply while the thread the reply goes to holds a message the session would take that is not yet stored,
/// or is stored and waits for a round (412 `stale_thread`). The bound of the check is the thread's read point in the
/// session's listener file, or, when that file holds none, the newest message the session stored from the thread. A
/// reply whose answered message a person outside the roster sent is refused (403), and the answer goes on the session
/// page.
pub async fn assert_fresh(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  reply: &ReplyTarget,
  messages: &[ThreadMessage],
) -> Result<(), ThreadReplyError> {
  let platform = adapter.platform();
  let thread_id = (platform.listener.thread_of)(&reply.origin)
    .ok_or_else(|| ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name)))?;
  let (meta, stored) = session_and_origin(features, platform, session_id).await?;
  let answered = answered_message_id(features, platform, &meta, reply, &thread_id)?;
  if let Some(answered) = answered.as_deref()
    && let Some(message) = messages.iter().find(|message| message.id == answered)
    && message.user.is_some()
    && message.bot_id.is_none()
    && !message.eligible
  {
    return Err(ThreadReplyError::refused(
      StatusCode::FORBIDDEN,
      format!(
        "refused: the {} message {} that this thread answers is from a person outside the roster; \
         write the answer on the session page",
        platform.display_name, message.id
      ),
    ));
  }
  let gated = roster_gated(platform, stored.as_ref(), &reply.origin);
  let (recorded, channel_floor) = match &reply.listener {
    Some(listener) => {
      let home = arrival::home_of(features)?;
      let read_points =
        listener_files::read_listener(&home, platform.name, &listener.key)?.map(|file| file.read_points);
      let recorded = read_points.as_ref().and_then(|points| points.get(&thread_id)).cloned();
      let channel_floor =
        if listener.thread { None } else { read_points.as_ref().and_then(|points| points.get("")).cloned() };
      (recorded, channel_floor)
    }
    None => (None, None),
  };
  // A thread with no recorded read point reads through the newest message the session stored from it: a thread stored
  // before read points were keyed per thread has none, and a session with no listener has none.
  let bound = match recorded {
    Some(point) => Some(point),
    None => newest_stored_in_thread(features, platform, &meta, &thread_id)?,
  };
  let mut new_messages: Vec<Value> = Vec::new();
  for message in messages {
    // A whole-channel listener's top-level post that the thread holds no bound for is checked against the channel's
    // floor: the listener passed it when it stored a later top-level post. Pending stored inputs are still reported
    // below by `waiting_inputs`.
    if message.id == thread_id
      && reply.listener.as_ref().is_some_and(|listener| !listener.thread)
      && bound.as_deref().or(channel_floor.as_deref()).is_some_and(|point| !id_after(platform, &message.id, point))
    {
      continue;
    }
    if bound.as_deref().is_some_and(|point| !id_after(platform, &message.id, point)) {
      continue;
    }
    if takes(adapter.as_ref(), gated, session_id, message)? {
      new_messages.push(message_view(platform, &message.id, message.user.as_deref(), &message.text));
    }
  }
  new_messages.extend(waiting_inputs(features, platform, session_id, &thread_id)?);
  if new_messages.is_empty() {
    return Ok(());
  }
  let mut detail = Map::new();
  detail.insert("error".to_string(), json!("stale_thread"));
  detail.insert("new_messages".to_string(), Value::Array(new_messages));
  detail.insert(platform.read_point_key(), json!(bound));
  Err(ThreadReplyError {
    status: StatusCode::PRECONDITION_FAILED,
    detail: ThreadDetail::Structured(Value::Object(detail)),
  })
}

/// The 412 entry of one message: its id under the platform's id label, its author and a preview of its text.
fn message_view(platform: &ThreadPlatform, id: &str, user: Option<&str>, text: &str) -> Value {
  json!({
    (platform.id_label): id,
    "user": user,
    "text_preview": text.chars().take(TEXT_PREVIEW_CHARS).collect::<String>(),
  })
}

/// The newest message id the session has stored from the thread: the bound of a session that listens to no place there.
fn newest_stored_in_thread(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  meta: &SessionMetadata,
  thread_id: &str,
) -> Result<Option<String>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(&meta.id)?;
  let ids = events.iter().filter_map(|event| stored_message_id(platform, event, thread_id));
  Ok(ids.max_by(|a, b| platform.id_key.key(a).cmp(&platform.id_key.key(b))))
}

/// The newest message a person sent that the session stored from the thread. A bot's post the session took does not
/// count: it is a bot's, whatever the thread holds after it.
fn newest_person_stored_in_thread(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  meta: &SessionMetadata,
  thread_id: &str,
) -> Result<Option<String>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(&meta.id)?;
  let person_events =
    events.iter().filter(|event| event.event_value().get(platform.name).and_then(|block| block.get(BOT_ID)).is_none());
  let ids = person_events.filter_map(|event| stored_message_id(platform, event, thread_id));
  Ok(ids.max_by(|a, b| platform.id_key.key(a).cmp(&platform.id_key.key(b))))
}

/// The message id a stored event carries for the thread `thread_id`, from its platform block: an arrival names it by
/// `message_id`, a summon by its mention key. The block names its thread under the key the platform's listener reads
/// the thread by (`ListenerPlace::thread_of`), so the lookup holds for every platform.
pub fn stored_message_id<E: ThreadEventData>(platform: &ThreadPlatform, event: &E, thread_id: &str) -> Option<String> {
  let event = event.event_value();
  let block = event.get(platform.name)?;
  if (platform.listener.thread_of)(block).as_deref() != Some(thread_id) {
    return None;
  }
  block.get("message_id").or_else(|| block.get(platform.mention_key)).and_then(Value::as_str).map(str::to_string)
}

/// The stored inputs of the thread that no round has claimed yet, as 412 entries.
fn waiting_inputs(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  thread_id: &str,
) -> Result<Vec<Value>, ThreadReplyError> {
  let dispatcher = features.startup.require::<charliebot_tasks::dispatch::Dispatcher>()?;
  let pending = dispatcher.pending_inputs(session_id)?;
  Ok(
    pending
      .iter()
      .filter_map(|event| {
        let id = stored_message_id(platform, event, thread_id)?;
        let value = event.event_value();
        let block = value.get(platform.name);
        let user = block.and_then(|block| block.get(crate::listener::arrival::SENDER_USER_ID)).and_then(Value::as_str);
        let text = value.get("content").and_then(Value::as_str).unwrap_or_default();
        Some(message_view(platform, &id, user, text))
      })
      .collect(),
  )
}
