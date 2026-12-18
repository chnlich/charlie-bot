//! The read view of the Feishu read commands: one message's view, with the self mark on the bot's own posts, and the bot's
//! Feishu name that the read output carries at the top level. The name lookup is one bot-info call per read; a failed
//! lookup is logged and the read goes on, because the self mark does not depend on the name.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::platforms::feishu::client::FeishuClient;
use crate::platforms::feishu::fields::{MESSAGE_ID, MESSAGE_TYPE, SELF_POST, THREAD_ID};
use crate::thread_entry::ThreadMessage;
use crate::thread_read;

/// The readback's view of one message: ids and topic, listed person's name when available, text, type, and read flags.
/// A message this bot's app posted carries the self mark; a person's or another bot's message carries none.
pub(super) fn message_view(
  message: &ThreadMessage,
  unread: bool,
  summon: bool,
  allowed: &BTreeMap<String, String>,
  own_app_id: &str,
) -> Value {
  let meta = message.metadata.as_ref();
  let field = |name: &str| meta.and_then(|meta| meta.get(name)).cloned().unwrap_or(Value::Null);
  let author_id = message.user.clone().or_else(|| message.bot_id.clone());
  let mut view = json!({
    (thread_read::ID): message.id,
    (MESSAGE_ID): field(MESSAGE_ID),
    (MESSAGE_TYPE): field(MESSAGE_TYPE),
    (THREAD_ID): field(THREAD_ID),
    (thread_read::AUTHOR_ID): author_id,
    (thread_read::PERSON): message.user.as_deref().and_then(|user| allowed.get(user)),
    (thread_read::TIMESTAMP): message.created_at,
    (thread_read::CONTENT): message.text,
    (thread_read::UNREAD): unread,
    (thread_read::SUMMON): summon,
  });
  if message.bot_id.as_deref() == Some(own_app_id) {
    view[SELF_POST] = json!(true);
  }
  view
}

/// The bot's Feishu display name for a read, or null when the bot-info lookup fails.
pub(super) async fn read_bot_name(client: &FeishuClient) -> Value {
  match client.bot_app_name().await {
    Ok(name) => json!(name),
    Err(error) => {
      tracing::warn!(event = "feishu_bot_name_unresolved", error = %error);
      Value::Null
    }
  }
}
