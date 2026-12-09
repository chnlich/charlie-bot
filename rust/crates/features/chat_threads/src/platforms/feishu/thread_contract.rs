//! The Feishu part of the thread reply contract: the read sentences. The shared contract supplies the platform line
//! and joins the part with the common docs.

use crate::listener::arrival::SENDER_USER_ID;
use crate::listener::place::{ListenerPlace, split_key, str_field};
use crate::thread_entry::{IdOrdering, ThreadPlatform};
use charliebot_core::event_types::MENTION_ID;

use crate::platforms::feishu::fields::{CHAT_ID, ROOT_ID, TENANT_KEY};
use crate::platforms::feishu::package::NAME;
use serde_json::{Value, json};

/// The command the reply-format contract names for posting a reply.
pub const REPLY_COMMAND: &str = "charliebot feishu reply";
/// The per-message character limit, which is also the chunking target. Feishu caps a text body at 150 KB.
pub const MAX_POST_CHARS: usize = 30000;
/// The command the contract names for reading the thread server-side.
pub const READ_COMMAND: &str = "charliebot feishu read";
/// The trigger-label prefix of a session's armed thread-follow record.
pub const FOLLOW_TRIGGER_PREFIX: &str = "feishu-thread-follow";

/// The Feishu platform as the shared contract reads it.
pub const FEISHU: ThreadPlatform = ThreadPlatform {
  name: NAME,
  display_name: "Feishu",
  reply_event_type: crate::platforms::feishu::event_types::FEISHU_REPLY,
  ack_event_type: crate::platforms::feishu::event_types::FEISHU_ACK,
  reply_command: REPLY_COMMAND,
  max_post_chars: MAX_POST_CHARS,
  scope_doc: "feishu_reply_scope.md",
  follow_trigger_prefix: FOLLOW_TRIGGER_PREFIX,
  id_key: IdOrdering::TimeThenId,
  recheck_after_failed_post: false,
  origin_field: crate::platforms::feishu::metadata::FEISHU_ORIGIN,
  watermark_field: crate::platforms::feishu::metadata::FEISHU_WATERMARK_ID,
  id_label: "id",
  mention_key: MENTION_ID,
  block_keys: &[CHAT_ID, ROOT_ID, MENTION_ID, SENDER_USER_ID],
  summon_line: "飞书 线程召唤",
  listener: ListenerPlace {
    key_of: listener_key,
    channel_key_of: listener_channel_key,
    thread_of: listener_thread,
    origin_of_key: listener_origin,
    thread_origin_in_channel: listener_thread_origin,
  },
};

/// The listener file key of a Feishu thread: `<tenant>-<chat>-<root>`, the root message the thread hangs from.
fn listener_key(origin: &Value) -> Option<String> {
  Some(format!("{}-{}-{}", str_field(origin, TENANT_KEY)?, str_field(origin, CHAT_ID)?, str_field(origin, ROOT_ID)?))
}

/// The listener file key of the chat a Feishu thread sits in: `<tenant>-<chat>`.
fn listener_channel_key(origin: &Value) -> Option<String> {
  Some(format!("{}-{}", str_field(origin, TENANT_KEY)?, str_field(origin, CHAT_ID)?))
}

/// The origin of one thread of the Feishu chat a chat listener's file key names.
fn listener_thread_origin(channel_key: &str, root_id: &str) -> Option<Value> {
  let parts = split_key(channel_key, 2)?;
  Some(json!({(TENANT_KEY): parts[0], (CHAT_ID): parts[1], (ROOT_ID): root_id}))
}

/// The thread id that keys a Feishu thread's read point: its `root_id`.
fn listener_thread(origin: &Value) -> Option<String> {
  str_field(origin, ROOT_ID)
}

/// The Feishu thread origin a listener file key names. Its `thread_id` stays absent until the bot replies.
fn listener_origin(key: &str) -> Option<Value> {
  let parts = split_key(key, 3)?;
  Some(json!({(TENANT_KEY): parts[0], (CHAT_ID): parts[1], (ROOT_ID): parts[2]}))
}

/// The Feishu part of the contract (`thread_contract_part`). It names no thread: the read command reaches it.
pub fn thread_contract_part() -> String {
  format!(
    "{}\n\
     用 `{READ_COMMAND}` 读这条话题（未读消息随之记为已读）；召唤指向话题外的内容时，用 `{READ_COMMAND} --chat` \
     读本群主聊天、`{READ_COMMAND} --topic <thread_id>` 读本群其他话题，两者只读、不记已读，也不读其他群。\n\
     回复挂着整个群的 session 时带 `--thread <MESSAGE_ID>`（MESSAGE_ID 是要回复的根消息），挂着一个话题时不带。\n\
     读回里 `summon: true` 的消息就是本轮要回答的召唤。\n\
     跟帖唤醒（`{FOLLOW_TRIGGER_PREFIX}`）：这批新消息已作为本轮的输入送达；话题里的其余消息用 `{READ_COMMAND}` 读。",
    FEISHU.platform_line()
  )
}
