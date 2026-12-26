//! The Slack part of the thread reply contract: the thread's address, the read sentence and the wake sentence. The
//! shared contract supplies the platform line and joins the part with the common docs.

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::SENDER_USER_ID;

use crate::platforms::slack::config::{self, SlackConfig};
use crate::session_line::LinkForm;
use crate::thread_contract::{OriginShape, listener_place};
use crate::thread_entry::{IdOrdering, ThreadPlatform};

use crate::platforms::slack::metadata::{SLACK_ORIGIN, STORED_THREAD_TS, SlackOrigin};

/// Slack's origin fields: the workspace, the channel, and the thread's `thread_ts`.
pub struct SlackShape;

impl OriginShape for SlackShape {
  const FIELDS: [&'static str; 3] = ["team_id", "channel_id", STORED_THREAD_TS];
}

/// The Slack platform as the shared contract reads it.
pub const SLACK: ThreadPlatform = ThreadPlatform {
  mention_form: slack_mention,
  name: config::NAME,
  display_name: "Slack",
  reply_event_type: crate::platforms::slack::event_types::SLACK_REPLY,
  ack_event_type: crate::platforms::slack::event_types::SLACK_ACK,
  reply_command: "charliebot slack reply",
  max_post_chars: 40000,
  link_form: LinkForm::Slack,
  scope_doc: "slack_reply_scope.md",
  follow_trigger_prefix: FOLLOW_TRIGGER_PREFIX,
  id_key: IdOrdering::Text,
  recheck_after_failed_post: true,
  origin_field: SLACK_ORIGIN,
  id_label: "ts",
  mention_key: "mention_ts",
  block_keys: &["channel_id", STORED_THREAD_TS, "mention_ts", SENDER_USER_ID],
  summon_line: "Slack 线程召唤",
  listener: listener_place::<SlackShape>(),
};

/// The trigger-label prefix of a session's armed thread-follow record.
pub(crate) const FOLLOW_TRIGGER_PREFIX: &str = "slack-thread-follow";

/// The operator mention the contract states: the `<@id>` form of the first `slack.allowed_user_ids` entry, or None
/// when the section names no operator.
pub fn operator_mention(cfg: &CharlieBotConfig) -> Option<String> {
  let section = cfg.section_value(config::NAME)?;
  let config = section.downcast_ref::<SlackConfig>().expect("slack is parsed as SlackConfig");
  config.allowed_user_ids.first().map(|user_id| slack_mention(user_id))
}

/// The Slack part of the contract for the thread `origin` names (`thread_contract_part`).
pub fn thread_contract_part(origin: &SlackOrigin, mention: Option<&str>) -> String {
  format!(
    "{}\n\
     本线程：channel `{}`、thread_ts `{}`；\
     用 slack 技能读线程（conversations.replies，channel 与 thread_ts 取上面的值）。\
     本次召唤是线程里最新一条 @ 机器人的消息，或挂着的监听收到的新消息。\n\
     {}",
    SLACK.platform_line(),
    origin.channel_id,
    origin.thread_ts,
    reply_rules(mention),
  )
}

/// The Slack part of the contract for a session that listens to the channel `channel_id` as a whole.
pub fn channel_contract_part(channel_id: &str, mention: Option<&str>) -> String {
  format!(
    "{}\n\
     本频道：channel `{channel_id}`，整个频道的监听；\
     用 slack 技能读频道与线程（conversations.replies，线程的 thread_ts 取消息里的值）。\
     本次召唤是频道里最新一条 @ 机器人的消息，或挂着的监听收到的新消息。\n\
     {}",
    SLACK.platform_line(),
    reply_rules(mention),
  )
}

/// The Slack part of the contract for a session that listens to more than one place, which `places` lists.
pub fn several_contract_part(places: &str, mention: Option<&str>) -> String {
  format!(
    "{}\n\
     {places}\n\
     用 slack 技能读频道与线程（conversations.replies，线程的 thread_ts 取上面或消息里的值）。\
     本次召唤是挂着的地点里最新一条 @ 机器人的消息，或监听收到的新消息。\n\
     {}",
    SLACK.platform_line(),
    reply_rules(mention),
  )
}

/// The reply, acknowledgement and follow-wake rules both Slack contract parts share.
fn reply_rules(mention: Option<&str>) -> String {
  let mention_line =
    mention.map_or(String::new(), |mention| format!("操作者的提及形式是 `{mention}`。\n"));
  format!(
    "回复命令在监听多个地点或整个频道时带 `--thread <ts>`（ts 是线程的 thread_ts 或要回复的那条消息），只监听一个线程时不带。\n\
     回复返回 412（`stale_thread`）时，这条回复未发出；确认 412 列出的每条消息后，回复放行。\n\
     确认用 `charliebot slack ack --message-id <ts> [...]`，每个 ts 是 412 列出的消息 id。\n\
     回复带 `--thread` 时，确认带上同一个 `--thread <ts>`。\n\
     确认返回 422 时，确认它点名的消息。\n\
     对话的成员只有操作者和机器人自己时，回复可以链接 CharlieBot 页面或文件。\n\
     {mention_line}\
     跟帖唤醒（`{FOLLOW_TRIGGER_PREFIX}`）：这批新消息已作为本轮的输入送达；线程里的其余消息用 slack 技能读\
     （conversations.replies）。"
  )
}

/// The form that mentions the user `user_id` in the platform's text.
pub(crate) fn slack_mention(user_id: &str) -> String {
  format!("<@{user_id}>")
}
