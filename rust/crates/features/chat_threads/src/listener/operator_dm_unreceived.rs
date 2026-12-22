//! The no-receiver path of an operator message in the operator DM that resolves to no listened place
//! (`answer_unreceived`). It ends in one of three ways: the message completes a pending direct-message start, a new
//! thread session takes an answer to a bot message, or the thread is told that no session received the message.

use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files;
use serde_json::Value;

use crate::listener::arrival::{self, Target};
use crate::listener::backfill;
use crate::listener::operator_dm::{dm_label, land_reopened, register, takes_reopen};
use crate::listener::operator_dm_place::{is_operator_dm_place, is_operator_message};
use crate::listener::sender_role::SenderRole;
use crate::session_lock::session_lock_for;
use crate::thread_base::{OperatorDm, ThreadAdapter, ThreadReplyError, arm_follow_trigger};
use crate::thread_entry::{self, Summon};
use crate::thread_message::ThreadMessage;

/// One thread line in the two languages the operator reads.
#[derive(Clone, Copy)]
pub struct Line {
  english: &'static str,
  chinese: &'static str,
}

impl Line {
  /// The Chinese text when the operator's message or the thread's first message holds Chinese characters.
  pub fn text(&self, chinese: bool) -> &'static str {
    if chinese { self.chinese } else { self.english }
  }
}

/// A new session took the answer.
pub const TAKEN: Line = Line {
  english: "The session that sent this message does not listen to this thread. A new session is taking your answer.",
  chinese: "发这条消息的会话没有在监听这个线程，已经开了一个新会话来处理你的回复。",
};

/// The new session did not start.
pub const FAILED: Line = Line {
  english: "No session received your answer. Please send it again on the CharlieBot web page.",
  chinese: "没有会话收到你的回复，请到 CharlieBot 网页上再发一次。",
};

/// The message answers no bot message.
pub const UNANSWERING: Line = Line {
  english: "No session received this, because it answers none of my messages. Reply in the thread of the message you \
            are answering.",
  chinese: "没有会话收到这条消息，因为它没有回复我发的任何消息。请在你要回复的那条消息的线程里回复。",
};

/// What the new session is told after the operator's words. `sender` is the session the first message's post record
/// names.
pub fn instruction(sender: Option<&str>) -> String {
  let named = sender
    .map(|id| format!(" The first message's post record names session {id}."))
    .unwrap_or_default();
  format!(
    "[The operator wrote the words above as an answer in a direct-message thread. The session that sent the thread's \
     first message does not listen to this thread, so you received the answer.{named} Find that session (the links in \
     the first message, or the run records), send it the operator's words verbatim and name their source, and reply in \
     this thread saying which session has them. When no session sent the first message, or you cannot find it, handle \
     the words yourself.]"
  )
}

fn has_chinese(text: &str) -> bool {
  text.chars().any(|c| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'))
}

/// The no-receiver path. A thread whose root is a session's post belongs to that session's pending DM start: the
/// registration completes and the message lands. An answer in a thread a bot message started goes to a new thread
/// session, or, when that start fails, gets the line that says so. A message that answers no bot message gets the line
/// that asks for a reply in a thread. Each message gets one line however often the event is redelivered. Messages from
/// other people and from any bot get nothing, and a place that is not the operator DM is left to the caller's usual
/// path. Returns the session that took the message.
pub async fn answer_unreceived(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  origin: &Value,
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
  let address = adapter.address_of(origin);
  let post_key = format!("{}-unreceived:{}", platform.name, message.id);
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let mut messages = match adapter.read_thread(origin, &config).await {
    Ok(messages) => messages,
    Err(error) => {
      tracing::error!(event = "operator_dm_thread_read_failed", platform = platform.name, error = %error);
      adapter.post(&address, FAILED.text(has_chinese(&message.text)), &post_key, "").await?;
      return Ok(None);
    }
  };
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
  let root = root_of(adapter, origin, &messages);
  let chinese = has_chinese(&message.text) || root.is_some_and(|root| has_chinese(&root.text));
  // Only a line posted after this message answers it: Feishu and Discord find a post by its text.
  let created_after = message.created_at.as_deref().unwrap_or_default();
  let posted = async |line: Line| {
    adapter
      .find_own_post_by_key(&address, &post_key, line.text(chinese), created_after, Some(&messages))
      .await
  };
  let answered = root.filter(|root| {
    root.bot_id.is_some() && platform.id_key.bare(&root.id) != platform.id_key.bare(&message.id)
  });
  let Some(root) = answered else {
    if !posted(UNANSWERING).await? {
      adapter.post(&address, UNANSWERING.text(chinese), &post_key, "").await?;
    }
    return Ok(None);
  };
  // A redelivery after a failed start keeps its line: the operator was told to send the answer again.
  if posted(FAILED).await? {
    return Ok(None);
  }
  match start_session(adapter, handles, origin, root, message).await {
    Ok(session_id) => {
      // Marked as the new session's own post, so it is not stored as one of its inputs.
      if !posted(TAKEN).await? {
        adapter.post(&address, TAKEN.text(chinese), &post_key, &session_id).await?;
      }
      Ok(Some(session_id))
    }
    Err(error) => {
      tracing::error!(event = "operator_dm_session_start_failed", platform = platform.name, error = %error);
      adapter.post(&address, FAILED.text(chinese), &post_key, "").await?;
      Ok(None)
    }
  }
}

/// The first message of the thread `origin` names, when the read holds it.
fn root_of<'a>(
  adapter: &Arc<dyn ThreadAdapter>,
  origin: &Value,
  messages: &'a [ThreadMessage],
) -> Option<&'a ThreadMessage> {
  let platform = adapter.platform();
  let thread_id = (platform.listener.thread_of)(origin)?;
  let bare = platform.id_key.bare(&thread_id);
  messages.iter().find(|message| platform.id_key.bare(&message.id) == bare)
}

/// Start the thread's session on the operator's answer, the way an `@` starts one: the session listens to the thread,
/// and its first input carries the thread's earlier messages, the answer and the `instruction`.
async fn start_session(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  origin: &Value,
  root: &ThreadMessage,
  message: &ThreadMessage,
) -> Result<String, ThreadReplyError> {
  let platform = adapter.platform();
  let summon = adapter.dm_summon(origin, &message.id).await?;
  let sender_session = adapter.own_post_session(root)?.filter(|id| !id.is_empty());
  let content = format!(
    "{}\n\n{}",
    thread_entry::summon_content(platform, Some(&message.text)),
    instruction(sender_session.as_deref())
  );
  let sender = adapter.sender_label(message).await?;
  thread_entry::accept_summon(
    adapter,
    handles,
    Summon {
      session_id: &summon.session_id,
      label: &dm_label(platform.display_name),
      origin,
      block: &summon.block,
      content: &content,
      user: message.user.as_deref(),
      sender: &sender,
      role: SenderRole::Operator,
    },
  )
  .await
}

/// The DM start `message` completes, when its thread's root message is a session's post: the place and the session
/// that posted the root. None when the root names no session or the session is gone.
async fn pending_dm(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  origin: &Value,
  messages: &[ThreadMessage],
) -> Result<Option<(OperatorDm, String)>, ThreadReplyError> {
  let platform = adapter.platform();
  let Some(root) = root_of(adapter, origin, messages) else {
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
  origin: &Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  if takes_reopen(adapter, features, target, origin, message).await? {
    return land_reopened(adapter, handles, target, origin, message).await;
  }
  if backfill::land_taken(adapter, features, target, origin, message, None).await?.is_some() {
    let log_fields = adapter.log_fields(&adapter.address_of(origin));
    arm_follow_trigger(platform, handles, session_id, &log_fields).await?;
    return Ok(Some(session_id.to_string()));
  }
  Ok(None)
}
