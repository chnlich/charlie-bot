//! The `sender_role` that a page's chat-platform message carries, which decides the side the page draws it on: the
//! operator's own message stands on the right. The aggregator writes it into the rendered message only; the stored
//! event and the agent's input keep what the listener wrote.

use charliebot_core::event_types::{
  BOT_ID, DISCORD_PLATFORM_KEY, NUDGE_OF, OPERATOR_SENDER_ROLE, SENDER_ROLE, SENDER_USER_ID,
  SLACK_PLATFORM_KEY, SUMMON_BACKLOG_PREFIX, is_auto_reply,
};
use serde_json::{Value, json};

use crate::StoreResult;
use crate::hooks::RuntimeEventHooks;

const OTHER_ROLE: &str = "other";
const BOT_ROLE: &str = "bot";

/// Set `sender_role` on the platform `block` of a message whose text is `content`. A stored role stands, except that
/// an auto reply an agent wrote in the operator's account is not the operator's own message. A block stored without a
/// role takes the one its sender shows. A block whose sender cannot be proven takes none, and a nudge takes none.
pub(crate) fn assign_sender_role(
  hooks: &dyn RuntimeEventHooks,
  platform: &str,
  content: &str,
  block: &mut Value,
) -> StoreResult<()> {
  let Some(fields) = block.as_object_mut() else { return Ok(()) };
  if fields.contains_key(NUDGE_OF) {
    return Ok(());
  }
  let role = match fields.get(SENDER_ROLE) {
    Some(stored) => stored.as_str().map(str::to_string),
    None => legacy_role(hooks, platform, fields)?.map(str::to_string),
  };
  let Some(mut role) = role else { return Ok(()) };
  // A summon's text can open with the thread's backlog; the sender's own text follows the first blank line.
  let own = content
    .strip_prefix(SUMMON_BACKLOG_PREFIX)
    .and_then(|backlog| backlog.split_once("\n\n"))
    .map_or(content, |(_, own)| own);
  if role == OPERATOR_SENDER_ROLE && is_auto_reply(own) {
    role = OTHER_ROLE.to_string();
  }
  fields.insert(SENDER_ROLE.to_string(), json!(role));
  Ok(())
}

/// The role of a block stored before listeners wrote one.
fn legacy_role(
  hooks: &dyn RuntimeEventHooks,
  platform: &str,
  fields: &serde_json::Map<String, Value>,
) -> StoreResult<Option<&'static str>> {
  if fields.contains_key(BOT_ID) {
    return Ok(Some(BOT_ROLE));
  }
  if let Some(sender) = fields.get(SENDER_USER_ID).and_then(Value::as_str) {
    let operator = hooks.is_operator_sender(platform, sender)?;
    return Ok(Some(if operator { OPERATOR_SENDER_ROLE } else { OTHER_ROLE }));
  }
  // Every listener that stored a block without a sender id admitted the operator's accounts alone on these two
  // platforms: Slack until baaf72935a (2026-11-23), where the same change began to store the id, and Discord until
  // 5f56906582 (2026-12-04), likewise. Feishu admitted any member of a chat with an operator in it, so its sender
  // stays unknown.
  Ok([SLACK_PLATFORM_KEY, DISCORD_PLATFORM_KEY].contains(&platform).then_some(OPERATOR_SENDER_ROLE))
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::Arc;

  use charliebot_core::event_types::AI_AUTO_REPLY_PREFIX;

  use super::*;
  use crate::hooks::{EmptyRuntimeEventHooks, EventRenderer};
  use crate::store::test_support::make_test_store_with_runtime;

  /// A platform config whose only operator account is `U_OWN`.
  struct Operator;

  impl RuntimeEventHooks for Operator {
    fn event_renderers(&self) -> StoreResult<Vec<(String, Arc<dyn EventRenderer>)>> {
      Ok(Vec::new())
    }

    fn is_operator_sender(&self, _platform: &str, sender: &str) -> StoreResult<bool> {
      Ok(sender == "U_OWN")
    }

    fn mark_sidebar_dirty(&self, _session_id: &str) {}

    fn drop_session_runtime_state(&self, _session_id: &str) {}

    fn copy_on_fork(&self, _parent_dir: &Path, _child_dir: &Path) -> StoreResult<()> {
      EmptyRuntimeEventHooks.copy_on_fork(_parent_dir, _child_dir)
    }
  }

  fn role(platform: &str, content: &str, mut block: Value) -> Value {
    assign_sender_role(&Operator, platform, content, &mut block).expect("the role is assigned");
    block[SENDER_ROLE].take()
  }

  #[test]
  fn a_block_stored_without_a_role_takes_the_one_its_sender_shows() {
    assert_eq!(role("slack", "hi", json!({"sender_user_id": "U_OWN"})), "operator");
    assert_eq!(role("slack", "hi", json!({"sender_user_id": "U_ELSE"})), "other");
    assert_eq!(role("slack", "hi", json!({"thread_ts": "1.0"})), "operator");
    assert_eq!(role("discord", "hi", json!({"thread_id": "1"})), "operator");
    assert_eq!(role("feishu", "hi", json!({"root_id": "r"})), Value::Null);
    assert_eq!(role("slack", "hi", json!({"bot_id": "B1"})), "bot");
    assert_eq!(role("slack", "hi", json!({"nudge_of": "e1"})), Value::Null);
  }

  #[test]
  fn an_agents_auto_reply_in_the_operators_account_is_not_the_operators() {
    let auto = format!(" {AI_AUTO_REPLY_PREFIX} done");
    let after_backlog = format!("{SUMMON_BACKLOG_PREFIX}A: old\n\n{auto}");
    for content in [auto.as_str(), after_backlog.as_str()] {
      assert_eq!(role("slack", content, json!({"sender_role": "operator"})), "other");
      assert_eq!(role("slack", content, json!({})), "other");
    }
    assert_eq!(role("slack", "hi", json!({"sender_role": "bot"})), "bot");
  }

  #[tokio::test]
  async fn the_page_shows_the_role_and_the_stored_line_and_agent_text_stay() {
    let (_home, store) = make_test_store_with_runtime(Arc::new(Operator));
    let stored = json!({"type": "agent_message", "id": "m1", "content": "status?",
      "from_session_name": "Sam Example", "slack": {"sender_user_id": "U_OWN"}});
    store.append_chat_event("own", stored.clone()).await.expect("the event is stored");
    let log = store.chat_events_path("own");
    let line = std::fs::read(&log).expect("the log is read");

    let events = store.load_chat_events_sync("own").expect("the events load");
    let messages = store.events_to_messages(&events).expect("the page renders");

    assert_eq!(messages[0]["slack"][SENDER_ROLE], OPERATOR_SENDER_ROLE);
    assert_eq!(messages[0]["content"], "status?");
    assert_eq!(std::fs::read(&log).expect("the log is read"), line);
    let kept = store.load_chat_events_sync("own").expect("the events load");
    assert!(kept[0].to_value()["slack"].get(SENDER_ROLE).is_none());
  }
}
