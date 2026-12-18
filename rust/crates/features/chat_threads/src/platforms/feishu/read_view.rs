//! The read view of the Feishu read commands: one message's resolved author and self mark, plus the bot name.

use serde_json::{Value, json};

use crate::platforms::feishu::fields::{MESSAGE_ID, MESSAGE_TYPE, SELF_POST, THREAD_ID};
use crate::platforms::feishu::members::GroupDirectory;
use crate::thread_entry::ThreadMessage;
use crate::thread_read;

/// The readback's view of one message: ids and topic, listed person's name when available, text, type, and read flags.
/// A message this bot's app posted carries the self mark; a person's or another bot's message carries none.
pub(super) fn message_view(
  message: &ThreadMessage,
  unread: bool,
  summon: bool,
  directory: &GroupDirectory<'_>,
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
    (thread_read::PERSON): directory.person(message),
    (thread_read::TIMESTAMP): message.created_at,
    (thread_read::CONTENT): message.text,
    (thread_read::UNREAD): unread,
    (thread_read::SUMMON): summon,
  });
  if message.bot_id.as_deref() == Some(directory.app_id.as_str()) {
    view[SELF_POST] = json!(true);
  }
  view
}

/// The top-level bot name for a read, from the same identity as the `bot` object and member labels.
pub(super) fn bot_name(directory: &GroupDirectory<'_>) -> Value {
  directory.bot_name_json()
}
