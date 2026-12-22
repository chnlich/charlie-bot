//! Where a session's reply may go, and the freshness gate that holds a reply to one thread until the session has taken
//! every message that thread holds.
//!
//! A session answers the place it listens to: its thread, or, for a channel, the thread named by `--thread`. A session
//! that listens to no place answers the thread its `@` summoned it from. The gate reads the thread the reply goes to
//! and refuses the reply while it cannot judge it. Every refusal is recorded on the session and posts nothing into the
//! thread, so the turn-end check gives the turn no notice for it (`refused_reply`). The refusals are checked in this
//! order: 502 when the read fails, 412 while the thread holds a message the session has not read, 403 when the operator
//! is not present in the place, and 409 when the answered message is not in the read.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files;
use charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::metadata::SessionMetadata;
use serde_json::{Map, Value, json};

use crate::listener::arrival::{self, Target};
use crate::listener::reply_list::{self, newest_stored_in_thread};
use crate::thread_base::{ThreadAdapter, ThreadDetail, ThreadPlatform, ThreadReplyError};
use crate::thread_event::ThreadEventData;
use crate::thread_message::ThreadMessage;

pub use crate::listener::reply_list::stored_message_id;

/// The thread a reply goes to, and the listener file of the session that names it (None when the session listens to no
/// place of that thread). A null `origin` means the session holds no place and no origin thread: the caller opens the
/// operator's direct-message place or keeps its 409.
#[derive(Clone, Debug)]
pub struct ReplyTarget {
  /// The thread origin the reply posts into.
  pub origin: Value,
  /// The listener file the reply is read through, when the session holds one for the place.
  pub listener: Option<Target>,
}

/// The named refusal (409) of a reply whose answered message the gate's read does not hold.
pub const ANSWERED_MESSAGE_MISSING: &str = "answered_message_missing";
/// The 403 detail of a reply whose operator is not present in the place the reply goes to.
pub const OPERATOR_ABSENT: &str = "operator_absent";
/// The named refusal (502) of a reply whose gate read of the thread fails.
pub const THREAD_READ_FAILED: &str = "thread_read_failed";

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
      let thread_id = (platform.listener.thread_of)(&listened).ok_or_else(|| {
        ThreadReplyError::failure(format!("the {} listener names no thread", platform.name))
      })?;
      reject_other_thread(thread, &thread_id, platform)?;
      let origin =
        stored.filter(|origin| (platform.listener.key_of)(origin).as_deref() == Some(key.as_str()));
      let origin = origin.unwrap_or(listened);
      let listener =
        Target { session_id: session_id.to_string(), key, read_key: thread_id, thread: true };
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
    let origin = (platform.listener.thread_origin_in_channel)(&key, thread).ok_or_else(|| {
      ThreadReplyError::failure(format!("the {} listener key names no channel", platform.name))
    })?;
    let listener = Target {
      session_id: session_id.to_string(),
      key,
      read_key: thread.to_string(),
      thread: false,
    };
    return Ok(ReplyTarget { origin, listener: Some(listener) });
  }
  // No listener and no origin thread: the reply opens the operator's direct-message place when the platform has one
  // (`post_reply_to_thread`); a platform without one keeps the 409 there.
  let Some(origin) = stored else {
    // A named thread is never replaced by the direct message.
    if thread.is_some() {
      return Err(ThreadReplyError::refused(
        StatusCode::CONFLICT,
        format!(
          "this session listens to no {} place, so it has no thread for --thread to name; run `{}` without --thread \
           to start a direct message",
          platform.display_name, platform.reply_command
        ),
      ));
    }
    return Ok(ReplyTarget { origin: Value::Null, listener: None });
  };
  let thread_id = (platform.listener.thread_of)(&origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })?;
  reject_other_thread(thread, &thread_id, platform)?;
  let key = (platform.listener.key_of)(&origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread key", platform.name))
  })?;
  if listener_files::read_listener(&home, platform.name, &key)?.is_some() {
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("Session no longer listens to this {} thread", platform.display_name),
    ));
  }
  Ok(ReplyTarget { origin, listener: None })
}

/// Refuse a named thread that is not the thread the session answers (422).
fn reject_other_thread(
  named: Option<&str>,
  answered: &str,
  platform: &ThreadPlatform,
) -> Result<(), ThreadReplyError> {
  match named {
    Some(named) if named != answered => Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!(
        "this session answers the {} thread {answered}; --thread names {named}",
        platform.display_name
      ),
    )),
    _ => Ok(()),
  }
}

/// The message a reply answers: the `--thread` message when the session listens to a whole channel, otherwise the newest
/// message the session stored from the thread, a bot's post included. A thread the session stored no message from
/// answers its root.
fn answered_message_id(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  meta: &SessionMetadata,
  reply: &ReplyTarget,
  thread_id: &str,
) -> Result<String, ThreadReplyError> {
  if reply.listener.as_ref().is_some_and(|listener| !listener.thread) {
    return Ok(thread_id.to_string());
  }
  Ok(
    newest_stored_in_thread(features, platform, meta, thread_id)?
      .unwrap_or_else(|| thread_id.to_string()),
  )
}

/// The thread id of a reply target's origin.
fn thread_id_of(platform: &ThreadPlatform, origin: &Value) -> Result<String, ThreadReplyError> {
  (platform.listener.thread_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })
}

/// Reads the thread the reply goes to, as the platform's gate read holds it (`read_for_reply`), and judges the reply on
/// it (`assert_fresh`). A failed read is refused by name (`THREAD_READ_FAILED`). Returns the messages the read holds,
/// which the post reads its own posts from.
pub async fn judge_reply(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  reply: &ReplyTarget,
  summon: Option<&str>,
  config: &CharlieBotConfig,
) -> Result<Vec<ThreadMessage>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let messages = match adapter.read_for_reply(&reply.origin, config).await {
    Ok(messages) => messages,
    Err(error) => {
      let thread_id = thread_id_of(platform, &reply.origin)?;
      let message =
        format!("the {} thread read of {thread_id} failed: {error:#}", platform.display_name);
      record_refusal(
        features,
        platform,
        session_id,
        summon,
        &format!("{THREAD_READ_FAILED}: {message}"),
      )
      .await?;
      return Err(named_refusal(THREAD_READ_FAILED, StatusCode::BAD_GATEWAY, &message));
    }
  };
  assert_fresh(adapter, handles, session_id, reply, summon, &messages).await?;
  Ok(messages)
}

/// Judges a reply on the thread it goes to, and refuses it while the judgment cannot pass. The thread must hold no message
/// the session would take and has not read (412 `stale_thread`, so the session reads it first). The operator must then be
/// present in the place (403 `operator_absent`), and the answered message must be in the read (409
/// `answered_message_missing`). The judgment is `reply_list::judge`.
pub async fn assert_fresh(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  reply: &ReplyTarget,
  summon: Option<&str>,
  messages: &[ThreadMessage],
) -> Result<(), ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let thread_id = thread_id_of(platform, &reply.origin)?;
  let (meta, _) = session_and_origin(features, platform, session_id).await?;
  let judgment =
    reply_list::judge(adapter, handles, &meta, &reply.origin, reply.listener.as_ref(), messages)
      .await?;
  if !judgment.listed.is_empty() {
    let count = judgment.listed.len();
    let new_messages: Vec<Value> = judgment.listed.into_iter().map(|(_, view)| view).collect();
    let text =
      format!("stale_thread: the thread holds {count} message(s) this session has not read");
    record_refusal(features, platform, session_id, summon, &text).await?;
    let mut detail = Map::new();
    detail.insert("error".to_string(), json!("stale_thread"));
    detail.insert("new_messages".to_string(), Value::Array(new_messages));
    detail.insert(platform.read_point_key(), json!(judgment.bound));
    return Err(ThreadReplyError {
      status: StatusCode::PRECONDITION_FAILED,
      detail: ThreadDetail::Structured(Value::Object(detail)),
    });
  }
  // The operator's own direct-message place always has the operator present; every other place asks the platform.
  let address = adapter.address_of(&reply.origin);
  if !adapter.is_operator_dm(&address).await? && !adapter.operator_present(&address).await? {
    let message = format!(
      "the {} operator is not present in this place; write the answer on the session page",
      platform.display_name
    );
    record_refusal(
      features,
      platform,
      session_id,
      summon,
      &format!("{OPERATOR_ABSENT}: {message}"),
    )
    .await?;
    return Err(named_refusal(OPERATOR_ABSENT, StatusCode::FORBIDDEN, &message));
  }
  let answered = answered_message_id(features, platform, &meta, reply, &thread_id)?;
  if messages
    .iter()
    .any(|message| platform.id_key.bare(&message.id) == platform.id_key.bare(&answered))
  {
    return Ok(());
  }
  let message = format!(
    "the {} message {answered} that this thread answers is not in the thread read",
    platform.display_name
  );
  record_refusal(
    features,
    platform,
    session_id,
    summon,
    &format!("{ANSWERED_MESSAGE_MISSING}: {message}"),
  )
  .await?;
  Err(named_refusal(ANSWERED_MESSAGE_MISSING, StatusCode::CONFLICT, &message))
}

/// The named refusal `code`: its status, and the `{error, message}` detail the CLI prints.
fn named_refusal(code: &str, status: StatusCode, message: &str) -> ThreadReplyError {
  ThreadReplyError {
    status,
    detail: ThreadDetail::Structured(json!({"error": code, "message": message})),
  }
}

/// Records a refusal of the gate on the session, as one `assistant_error` event whose content is `text`, and logs it.
/// A reply that answers a summon also gives the record the summon's refusal request id, which `refused_reply` reads.
/// Nothing reaches the thread. A record that fails to persist fails the call.
async fn record_refusal(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  summon: Option<&str>,
  text: &str,
) -> Result<(), ThreadReplyError> {
  let mut event = json!({"type": event_types::ASSISTANT_ERROR, "content": text});
  if let Some(summon) = summon {
    event[event_types::REQUEST_ID] = json!(platform.refusal_request_id(summon));
  }
  features.store.persist_and_broadcast(session_id, event).await?;
  let log_event = format!("{}_reply_refused", platform.name);
  tracing::warn!(event = %log_event, session = session_id, refusal = %text);
  Ok(())
}

/// Whether the session's log holds a refusal of the gate for a reply to the summon `summon_id`. The turn-end check reads
/// it: a turn whose reply the gate refused gets no no-reply notice in the thread.
pub fn refused_reply<E: ThreadEventData>(
  platform: &ThreadPlatform,
  events: &[E],
  summon_id: &str,
) -> bool {
  let request_id = platform.refusal_request_id(summon_id);
  events.iter().any(|event| {
    event.event_value().get(event_types::REQUEST_ID).and_then(Value::as_str)
      == Some(request_id.as_str())
  })
}
