//! The Discord part of the thread reply contract: the read sentences. The shared contract supplies the platform line
//! and joins the part with the common docs.

use crate::listener::arrival::SENDER_USER_ID;
use crate::listener::place::{ListenerPlace, split_key, str_field};
use crate::thread_entry::{IdOrdering, ThreadPlatform};
use charliebot_core::event_types::MENTION_ID;

use serde_json::{Value, json};

use crate::platforms::discord::metadata::{DISCORD_ORIGIN, DISCORD_WATERMARK_ID};
use crate::platforms::discord::origin_keys::{CHANNEL_ID, GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID};

/// The command the reply-format contract names for posting a reply.
pub const REPLY_COMMAND: &str = "charliebot discord reply";
/// Discord's per-message text limit, which is also the chunking target.
pub const MAX_POST_CHARS: usize = 2000;
/// The command the contract names for reading the thread server-side.
pub const READ_COMMAND: &str = "charliebot discord read";
/// The trigger-label prefix of a session's armed thread-follow record.
pub const FOLLOW_TRIGGER_PREFIX: &str = "discord-thread-follow";

/// The Discord platform as the shared contract reads it.
pub const DISCORD: ThreadPlatform = ThreadPlatform {
  name: "discord",
  display_name: "Discord",
  reply_event_type: crate::platforms::discord::event_types::DISCORD_REPLY,
  ack_event_type: crate::platforms::discord::event_types::DISCORD_ACK,
  reply_command: REPLY_COMMAND,
  max_post_chars: MAX_POST_CHARS,
  scope_doc: "discord_reply_scope.md",
  follow_trigger_prefix: FOLLOW_TRIGGER_PREFIX,
  id_key: IdOrdering::Snowflake,
  recheck_after_failed_post: false,
  origin_field: DISCORD_ORIGIN,
  watermark_field: DISCORD_WATERMARK_ID,
  id_label: "id",
  mention_key: MENTION_ID,
  block_keys: &[GUILD_ID, CHANNEL_ID, THREAD_ID, MENTION_ID, SENDER_USER_ID],
  summon_line: "Discord 线程召唤",
  listener: ListenerPlace {
    key_of: listener_key,
    channel_key_of: listener_channel_key,
    thread_of: listener_thread,
    origin_of_key: listener_origin,
    thread_origin_in_channel: listener_thread_origin,
  },
};

/// The listener file key of a Discord thread: `<guild>-<parent channel>-<thread>`.
fn listener_key(origin: &Value) -> Option<String> {
  Some(format!(
    "{}-{}-{}",
    str_field(origin, GUILD_ID)?,
    str_field(origin, PARENT_CHANNEL_ID)?,
    str_field(origin, THREAD_ID)?
  ))
}

/// The listener file key of the channel a Discord thread sits in: `<guild>-<parent channel>`.
fn listener_channel_key(origin: &Value) -> Option<String> {
  Some(format!("{}-{}", str_field(origin, GUILD_ID)?, str_field(origin, PARENT_CHANNEL_ID)?))
}

/// The origin of one thread of the Discord channel a channel listener's file key names.
fn listener_thread_origin(channel_key: &str, thread_id: &str) -> Option<Value> {
  let parts = split_key(channel_key, 2)?;
  Some(json!({
    (GUILD_ID): parts[0],
    (PARENT_CHANNEL_ID): parts[1],
    (THREAD_ID): thread_id,
    (CHANNEL_ID): parts[1],
  }))
}

/// The thread id that keys a Discord thread's read point: its `thread_id`.
fn listener_thread(origin: &Value) -> Option<String> {
  str_field(origin, THREAD_ID)
}

/// The Discord thread origin a listener file key names.
fn listener_origin(key: &str) -> Option<Value> {
  let parts = split_key(key, 3)?;
  Some(json!({(GUILD_ID): parts[0], (PARENT_CHANNEL_ID): parts[1], (THREAD_ID): parts[2]}))
}

/// The Discord part of the contract (`thread_contract_part`). It names no thread: the read command reaches it.
pub fn thread_contract_part() -> String {
  format!(
    "{}\n\
     用 `{READ_COMMAND}` 读这条线程（服务端代读，返回 bot 在这条线程里能看到的消息，未读的随之记为已读）。\n\
     回复挂着整个频道的 session 时带 `--thread <MESSAGE_ID>`（MESSAGE_ID 是要回复的根消息），挂着一个线程时不带。\n\
     读回里 `summon: true` 的消息就是本轮要回答的召唤。\n\
     跟帖唤醒（`{FOLLOW_TRIGGER_PREFIX}`）：这批新消息已作为本轮的输入送达；线程里的其余消息用 `{READ_COMMAND}` 读。",
    DISCORD.platform_line()
  )
}
