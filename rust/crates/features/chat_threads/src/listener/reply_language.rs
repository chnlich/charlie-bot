//! The reply-language hold: a reply into an existing thread whose language differs from the one the thread sets
//! posts nothing. The freshness gate's read (`reply::judge_reply`) is judged by `charliebot_core::reply::language_hold`
//! on the messages it already holds, so the check costs no further platform call and no model call. A hold is recorded
//! on the session like the gate's other refusals and answered 422 with the expected language, what sets it and the
//! language the reply shows; `--keep-language` skips it.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::reply::{LanguageBasis, LanguageMessage, language_hold};
use charliebot_session_api::Handles;
use serde_json::{Map, Value, json};

use crate::listener::reply::{ReplyTarget, record_refusal, thread_id_of};
use crate::thread_base::{ThreadAdapter, ThreadDetail, ThreadReplyError};
use crate::thread_message::ThreadMessage;

/// The named refusal of a reply whose language differs from the one its thread sets.
pub const WRONG_LANGUAGE: &str = "wrong_language";

/// Holds `text` when the language it shows differs from the language `messages` set for a reply. `messages` is the
/// freshness gate's read of the thread, oldest first; `summon` is the summon the reply answers, for the refusal's
/// record. A held reply is recorded on the session and refused 422; nothing reaches the thread.
pub(crate) async fn hold(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  reply: &ReplyTarget,
  summon: Option<&str>,
  messages: &[ThreadMessage],
  text: &str,
) -> Result<(), ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let mut language_messages = Vec::with_capacity(messages.len());
  for message in messages {
    let own = own_post(adapter, message).await?;
    language_messages.push(LanguageMessage {
      text: adapter.language_text(message),
      own,
      person: !own && message.bot_id.is_none(),
    });
  }
  let Some(hold) = language_hold(&language_messages, text) else {
    return Ok(());
  };
  let thread_id = thread_id_of(platform, &reply.origin)?;
  let reason = match hold.basis {
    LanguageBasis::Message => "the new messages set it",
    LanguageBasis::Thread => "the thread's messages set it",
    LanguageBasis::OwnPosts => "the bot's own posts set it",
    LanguageBasis::Default => "no message sets a language",
  };
  let message = format!(
    "the reply is in {} but the {} thread expects {}: {reason}. \
     Write the reply in {}, or pass --keep-language \"<reason>\" to post it as written.",
    hold.reply.name(),
    platform.display_name,
    hold.expected.name(),
    hold.expected.name(),
  );
  record_refusal(
    features,
    platform,
    session_id,
    &thread_id,
    summon,
    &format!("{WRONG_LANGUAGE}: {message}"),
  )
  .await?;
  let mut detail = Map::new();
  detail.insert("error".to_string(), json!(WRONG_LANGUAGE));
  detail.insert("message".to_string(), json!(message));
  detail.insert("expected".to_string(), json!(hold.expected.as_str()));
  detail.insert("basis".to_string(), json!(hold.basis.as_str()));
  detail.insert("reply".to_string(), json!(hold.reply.as_str()));
  Err(ThreadReplyError {
    status: StatusCode::UNPROCESSABLE_ENTITY,
    detail: ThreadDetail::Structured(Value::Object(detail)),
  })
}

/// Whether `message` is a post of the bot itself, by any of its sessions: the session record its post wrote, or the
/// bot's identity for a post that predates the record.
async fn own_post(
  adapter: &Arc<dyn ThreadAdapter>,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  if adapter.own_post_session(message)?.is_some() {
    return Ok(true);
  }
  adapter.is_bot_post(message).await
}
