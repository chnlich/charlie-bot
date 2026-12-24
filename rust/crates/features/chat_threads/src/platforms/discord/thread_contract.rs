//! The Discord part of the thread reply contract: the read sentences. The shared contract supplies the platform line
//! and joins the part with the common docs.

use crate::listener::arrival::SENDER_USER_ID;
use crate::session_line::LinkForm;
use crate::thread_contract::{OriginShape, listener_place};
use crate::thread_entry::{IdOrdering, ThreadPlatform};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::MENTION_ID;

use crate::platforms::discord::config::{self, DiscordConfig};
use crate::platforms::discord::metadata::DISCORD_ORIGIN;
use crate::platforms::discord::origin_keys::{CHANNEL_ID, GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID};

/// Discord's origin fields: the guild, the parent channel, and the thread id. A channel listener's thread origin also
/// carries the channel id.
pub struct DiscordShape;

impl OriginShape for DiscordShape {
  const FIELDS: [&'static str; 3] = [GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID];
  const CHANNEL_ID_FIELD: Option<&'static str> = Some(CHANNEL_ID);
}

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
  mention_form: discord_mention,
  name: config::NAME,
  display_name: "Discord",
  reply_event_type: crate::platforms::discord::event_types::DISCORD_REPLY,
  ack_event_type: crate::platforms::discord::event_types::DISCORD_ACK,
  reply_command: REPLY_COMMAND,
  max_post_chars: MAX_POST_CHARS,
  link_form: LinkForm::Plain,
  scope_doc: "discord_reply_scope.md",
  follow_trigger_prefix: FOLLOW_TRIGGER_PREFIX,
  id_key: IdOrdering::Snowflake,
  recheck_after_failed_post: false,
  origin_field: DISCORD_ORIGIN,
  id_label: "id",
  mention_key: MENTION_ID,
  block_keys: &[GUILD_ID, PARENT_CHANNEL_ID, CHANNEL_ID, THREAD_ID, MENTION_ID, SENDER_USER_ID],
  summon_line: "Discord 线程召唤",
  listener: listener_place::<DiscordShape>(),
};

/// The operator mention the contract states: the `<@id>` form of the first key of `discord.allowed_users`, or None
/// when the map names no operator.
pub fn operator_mention(cfg: &CharlieBotConfig) -> Option<String> {
  let section = cfg.section_value(config::NAME)?;
  let config = section.downcast_ref::<DiscordConfig>().expect("discord is parsed as DiscordConfig");
  config.allowed_users.keys().next().map(|user_id| discord_mention(user_id))
}

/// The Discord part of the contract (`thread_contract_part`). It names no thread: the read command reaches it.
pub fn thread_contract_part(mention: Option<&str>) -> String {
  contract_part(String::new(), mention)
}

/// The contract for a session that listens to more than one place, which `places` lists.
pub fn several_contract_part(places: &str, mention: Option<&str>) -> String {
  contract_part(format!("{places}\n"), mention)
}

/// The Discord contract for a session that listens to the channel `channel_id` as a whole.
pub fn channel_contract_part(channel_id: &str, mention: Option<&str>) -> String {
  contract_part(format!("本频道：channel `{channel_id}`。\n"), mention)
}

fn contract_part(place_lines: String, mention: Option<&str>) -> String {
  let mention_line =
    mention.map_or(String::new(), |mention| format!("操作者的提及形式是 `{mention}`。\n"));
  format!(
    "{}\n\
     {place_lines}\
     用 `{READ_COMMAND}` 读这条线程（服务端代读，返回 bot 在这条线程里能看到的消息，未读的随之记为已读）。\n\
     回复在监听多个地点或整个频道时带 `--thread <MESSAGE_ID>`（MESSAGE_ID 是线程 id 或要回复的根消息），只监听一个线程时不带；读命令同样接受 `--thread`。\n\
     回复返回 412（`stale_thread`）时，`{READ_COMMAND}` 把 412 列出的消息标为已读，之后回复放行。\n\
     读回里 `summon: true` 的消息是本轮的召唤；是否回复见 `thread_reply_format.md` 的 Summons and replies 一节。\n\
     {mention_line}\
     跟帖唤醒（`{FOLLOW_TRIGGER_PREFIX}`）：这批新消息已作为本轮的输入送达；线程里的其余消息用 `{READ_COMMAND}` 读。",
    DISCORD.platform_line()
  )
}

/// The form that mentions the user `user_id` in the platform's text.
fn discord_mention(user_id: &str) -> String {
  format!("<@{user_id}>")
}

#[cfg(test)]
mod tests {
  use super::channel_contract_part;

  #[test]
  fn a_whole_channel_contract_names_the_channel_and_reply_target() {
    let part = channel_contract_part("900000000000000020", Some("<@700000000000000001>"));
    assert!(part.contains("channel `900000000000000020`"), "{part}");
    assert!(part.contains("--thread <MESSAGE_ID>"), "{part}");
    assert!(part.contains("操作者的提及形式是 `<@700000000000000001>`"), "{part}");
    assert!(!channel_contract_part("900000000000000020", None).contains("提及形式"));
  }
}
