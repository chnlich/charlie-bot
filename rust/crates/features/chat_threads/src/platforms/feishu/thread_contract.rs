//! The Feishu part of the thread reply contract: the read sentences. The shared contract supplies the platform line
//! and joins the part with the common docs.

use crate::listener::arrival::SENDER_USER_ID;
use crate::listener::sender_role::BOT_NAME;
use crate::session_line::LinkForm;
use crate::thread_contract::{OriginShape, listener_place};
use crate::thread_entry::{IdOrdering, ThreadPlatform};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::MENTION_ID;

use crate::platforms::feishu::config::FeishuConfig;
use crate::platforms::feishu::fields::{
  BOT_NAME as READ_BOT_NAME, CHAT_ID, ROOT_ID, SELF_POST, TENANT_KEY,
};
use crate::platforms::feishu::mentions::is_all;
use crate::platforms::feishu::package::NAME;

/// Feishu's origin fields: the tenant, the chat, and the root message the thread hangs from.
pub struct FeishuShape;

impl OriginShape for FeishuShape {
  const FIELDS: [&'static str; 3] = [TENANT_KEY, CHAT_ID, ROOT_ID];
}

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
  mention_form: feishu_mention,
  name: NAME,
  display_name: "Feishu",
  reply_event_type: crate::platforms::feishu::event_types::FEISHU_REPLY,
  ack_event_type: crate::platforms::feishu::event_types::FEISHU_ACK,
  reply_command: REPLY_COMMAND,
  max_post_chars: MAX_POST_CHARS,
  link_form: LinkForm::Plain,
  scope_doc: "feishu_reply_scope.md",
  follow_trigger_prefix: FOLLOW_TRIGGER_PREFIX,
  id_key: IdOrdering::TimeThenId,
  recheck_after_failed_post: false,
  origin_field: crate::platforms::feishu::metadata::FEISHU_ORIGIN,
  id_label: "id",
  mention_key: MENTION_ID,
  block_keys: &[CHAT_ID, ROOT_ID, MENTION_ID, SENDER_USER_ID, BOT_NAME],
  summon_line: "飞书 线程召唤",
  listener: listener_place::<FeishuShape>(),
};

/// The operator mention the contract states: the `@alias` form of the first alias of `feishu.allowed_users` that the
/// reply rewrite resolves, or None when the map names no operator.
pub fn operator_mention(cfg: &CharlieBotConfig) -> Option<String> {
  let section = cfg.section_value(NAME)?;
  let config = section.downcast_ref::<FeishuConfig>().expect("feishu is parsed as FeishuConfig");
  config
    .allowed_users
    .values()
    .find(|alias| !alias.is_empty() && !is_all(alias))
    .map(|alias| format!("@{alias}"))
}

/// The Feishu part of the contract (`thread_contract_part`). It names no thread: the read command reaches it.
pub fn thread_contract_part(mention: Option<&str>) -> String {
  contract_part(String::new(), mention)
}

/// The contract for a session that listens to more than one place, which `places` lists.
pub fn several_contract_part(places: &str, mention: Option<&str>) -> String {
  contract_part(format!("{places}\n"), mention)
}

/// The Feishu contract for a session that listens to the chat `chat_id` as a whole.
pub fn channel_contract_part(chat_id: &str, mention: Option<&str>) -> String {
  contract_part(format!("本群：chat `{chat_id}`。\n"), mention)
}

fn contract_part(place_lines: String, mention: Option<&str>) -> String {
  let mention_line =
    mention.map_or(String::new(), |mention| format!("操作者的提及形式是 `{mention}`。\n"));
  format!(
    "{}\n\
     {place_lines}\
     用 `{READ_COMMAND}` 读这条话题（未读消息随之记为已读）；召唤指向话题外的内容时，用 `{READ_COMMAND} --chat` \
     读本群主聊天、`{READ_COMMAND} --topic <thread_id>` 读本群其他话题，两者只读、不记已读，也不读其他群。\n\
     回复在监听多个地点或整个群时带 `--thread <MESSAGE_ID>`（MESSAGE_ID 是话题根消息或要回复的根消息），只监听一个话题时不带；读和下载命令同样接受 `--thread`。\n\
     回复返回 412（`stale_thread`）时，`{READ_COMMAND}` 把 412 列出的消息标为已读，之后回复放行。\n\
     读回里 `summon: true` 的消息是本轮的召唤；是否回复见 `thread_reply_format.md` 的 Summons and replies 一节。\n\
     `{READ_COMMAND}` 返回顶层的 `bot`（飞书名与 open_id）、`{READ_BOT_NAME}` 和 `members`（群成员的真实飞书名、open_id 与 \
     operator 标记）。消息的 `{SELF_POST}: true` 表示它由本机器人发出；`bot.name` 和 `{READ_BOT_NAME}` 都是本机器人的飞书名。\n\
     `{REPLY_COMMAND}` 会把回复文本中匹配群成员的 `@<飞书名>` 或 operator 别名转成飞书提及 `<at user_id=\"...\">...</at>`。已有 `<at>` 标签、`@all` 和邮箱地址保持原样。\n\
     {mention_line}\
     跟帖唤醒（`{FOLLOW_TRIGGER_PREFIX}`）：这批新消息已作为本轮的输入送达；话题里的其余消息用 `{READ_COMMAND}` 读。",
    FEISHU.platform_line()
  )
}

/// The form that mentions the user `user_id` in the platform's text.
fn feishu_mention(user_id: &str) -> String {
  format!("<at user_id=\"{user_id}\"></at>")
}

#[cfg(test)]
mod tests {
  use super::{channel_contract_part, feishu_mention, thread_contract_part};

  #[test]
  fn a_whole_chat_contract_names_the_chat_and_reply_target() {
    let part = channel_contract_part("oc_synthetic_chat", Some("@tester"));
    assert!(part.contains("chat `oc_synthetic_chat`"), "{part}");
    assert!(part.contains("--thread <MESSAGE_ID>"), "{part}");
    assert!(part.contains("操作者的提及形式是 `@tester`"), "{part}");
    assert!(!channel_contract_part("oc_synthetic_chat", None).contains("提及形式"));
  }

  #[test]
  fn a_feishu_contract_documents_automatic_name_and_alias_mentions() {
    let mention = feishu_mention("<author_id>");
    assert_eq!(mention, "<at user_id=\"<author_id>\"></at>");
    for part in
      [thread_contract_part(Some("@tester")), channel_contract_part("oc_synthetic_chat", None)]
    {
      assert!(part.contains("@<飞书名>"), "{part}");
      assert!(part.contains("operator 别名"), "{part}");
      assert!(part.contains(r#"<at user_id="...">...</at>"#), "{part}");
    }
  }

  #[test]
  fn a_feishu_contract_says_the_bot_name_and_self_mark_mean_the_agent() {
    let part = thread_contract_part(None);
    assert!(part.contains("`self: true`"), "{part}");
    assert!(part.contains("`bot_name`"), "{part}");
  }
}
