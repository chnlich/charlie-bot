//! The posts of a reply that opens a direct message, whose root holds the session line (`session_line`) above the
//! text, and the check a retry of that reply makes for the root it already posted.

use axum::http::StatusCode;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_store::SharedChatEvent;
use charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL;
use serde_json::Value;

use crate::session_line::{session_line, session_url};
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};
use crate::thread_event::REPLY_THREAD;
use crate::thread_message::ThreadMessage;

/// The split of `text` by `split`, with the session's line above the first post. The line takes at most half of
/// the platform's limit, so every post fits and a long name does not scatter the text over many posts.
pub(super) async fn bodies(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  config: &CharlieBotConfig,
  session_id: &str,
  text: &str,
  split: fn(&str, usize) -> Vec<String>,
) -> Result<Vec<String>, ThreadReplyError> {
  let name = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))?
    .name;
  let url = config.server.public_url.as_deref().map(|public| session_url(public, session_id));
  let limit = platform.max_post_chars;
  let Some(line) = session_line(platform.link_form, &name, url.as_deref(), limit / 2) else {
    return Ok(split(text, limit));
  };
  let mut chunks = split(text, limit - line.chars().count() - 1);
  chunks[0] = format!("{line}\n{}", chunks[0]);
  Ok(chunks)
}

/// Whether the send is the keyed retry of the send that opened this direct message, whose root, the post of its first
/// chunk with `body`, is already at the thread `thread_id` among `messages`. Such a retry splits the text as that send
/// did. A thread with a stored reply holds no such retry, and a platform that finds a post by its text would take a
/// repeat of the first text for the root.
pub(super) async fn retries_opening(
  adapter: &dyn ThreadAdapter,
  address: &Value,
  chat_events: &[SharedChatEvent],
  messages: &[ThreadMessage],
  thread_id: &str,
  request_id: Option<&str>,
  body: &str,
) -> Result<bool, ThreadReplyError> {
  let platform = adapter.platform();
  let replied = chat_events.iter().any(|event| {
    event.get(platform.reply_event_type).is_some_and(|reply| reply[REPLY_THREAD] == thread_id)
  });
  let root = messages
    .iter()
    .find(|message| platform.id_key.bare(&message.id) == platform.id_key.bare(thread_id));
  let (Some(request_id), Some(root), false) = (request_id, root, replied) else {
    return Ok(false);
  };
  adapter
    .find_own_post_by_key(
      address,
      &format!("{request_id}#1"),
      body,
      "",
      Some(std::slice::from_ref(root)),
    )
    .await
    .map_err(ThreadReplyError::failure)
}
