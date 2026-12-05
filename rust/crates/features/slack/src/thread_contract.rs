//! The Slack part of the thread reply contract: the thread's address, the read sentence and the wake sentence. The
//! shared contract supplies the platform line and joins the part with the common docs.

use charliebot_chat_threads::listener::arrival::SENDER_USER_ID;
use charliebot_chat_threads::listener::place::{ListenerPlace, split_key, str_field};
use charliebot_chat_threads::thread_entry::{IdOrdering, ThreadPlatform};
use serde_json::{Value, json};

use crate::metadata::{SLACK_ORIGIN, SLACK_WATERMARK_TS, STORED_THREAD_TS, SlackOrigin};

/// The Slack platform as the shared contract reads it.
pub const SLACK: ThreadPlatform = ThreadPlatform {
  name: "slack",
  display_name: "Slack",
  reply_event_type: crate::event_types::SLACK_REPLY,
  ack_event_type: crate::event_types::SLACK_ACK,
  reply_command: "charliebot slack reply",
  max_post_chars: 40000,
  scope_doc: "slack_reply_scope.md",
  follow_trigger_prefix: FOLLOW_TRIGGER_PREFIX,
  id_key: IdOrdering::Text,
  recheck_after_failed_post: true,
  origin_field: SLACK_ORIGIN,
  watermark_field: SLACK_WATERMARK_TS,
  id_label: "ts",
  mention_key: "mention_ts",
  block_keys: &["channel_id", STORED_THREAD_TS, "mention_ts", SENDER_USER_ID],
  summon_line: "Slack 线程召唤",
  listener: ListenerPlace {
    key_of: listener_key,
    channel_key_of: listener_channel_key,
    thread_of: listener_thread,
    origin_of_key: listener_origin,
    thread_origin_in_channel: listener_thread_origin,
  },
};

/// The listener file key of a Slack thread: `<team>-<channel>-<thread_ts>`.
fn listener_key(origin: &Value) -> Option<String> {
  Some(format!(
    "{}-{}-{}",
    str_field(origin, "team_id")?,
    str_field(origin, "channel_id")?,
    str_field(origin, STORED_THREAD_TS)?
  ))
}

/// The listener file key of the channel a Slack thread sits in: `<team>-<channel>`.
fn listener_channel_key(origin: &Value) -> Option<String> {
  Some(format!("{}-{}", str_field(origin, "team_id")?, str_field(origin, "channel_id")?))
}

/// The origin of one thread of the Slack channel a channel listener's file key names.
fn listener_thread_origin(channel_key: &str, thread_ts: &str) -> Option<Value> {
  let parts = split_key(channel_key, 2)?;
  Some(json!({"team_id": parts[0], "channel_id": parts[1], (STORED_THREAD_TS): thread_ts}))
}

/// The thread id that keys a Slack thread's read point: its `thread_ts`.
fn listener_thread(origin: &Value) -> Option<String> {
  str_field(origin, STORED_THREAD_TS)
}

/// The Slack thread origin a listener file key names.
fn listener_origin(key: &str) -> Option<Value> {
  let parts = split_key(key, 3)?;
  Some(json!({"team_id": parts[0], "channel_id": parts[1], (STORED_THREAD_TS): parts[2]}))
}

/// The trigger-label prefix of a session's armed thread-follow record.
pub(crate) const FOLLOW_TRIGGER_PREFIX: &str = "slack-thread-follow";

/// The Slack part of the contract for the thread `origin` names (`thread_contract_part`).
pub fn thread_contract_part(origin: &SlackOrigin) -> String {
  format!(
    "{}\n\
     本线程：channel `{}`、thread_ts `{}`；\
     用 slack 技能读线程（conversations.replies，channel 与 thread_ts 取上面的值）。\
     本次召唤是线程里最新一条 @ 机器人的消息，或挂着的监听收到的新消息。\n\
     回复命令挂着整个频道时带 `--thread <ts>`（ts 是要回复的那条消息），挂着一个线程时不带。\n\
     跟帖唤醒（`{FOLLOW_TRIGGER_PREFIX}`）：这批新消息已作为本轮的输入送达；线程里的其余消息用 slack 技能读\
     （conversations.replies）。",
    SLACK.platform_line(),
    origin.channel_id,
    origin.thread_ts,
  )
}
