//! The group's member directory: the member list as `ChatMember`s, the directory a read or a sender label resolves
//! names through, and the `members`, `bot` and `person` fields a `feishu read` returns. The reply's operator check
//! reads the list fresh on every call, and each label batch or read resolves names through its own fresh list. The
//! bot's identity is kept for the process.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context;
use serde_json::{Value, json};

use crate::platforms::feishu::client::{BotInfo, FeishuClient, Page};
use crate::platforms::feishu::fields::CHAT_ID;
use crate::thread_message::ThreadMessage;

/// One group member as the member list names it: the open_id messages and replies key on, and the name the member
/// goes by inside the group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatMember {
  pub open_id: String,
  pub name: String,
}

/// Every member of `chat_id`, every page read fresh. The operator check and a reply's mention rewrite read this, so a
/// membership change is seen on the next call.
pub async fn chat_members_all(
  client: &FeishuClient,
  chat_id: &str,
) -> anyhow::Result<Vec<ChatMember>> {
  let mut members = Vec::new();
  let mut page_token = None;
  loop {
    let Page { items, next_page_token } =
      client.chat_members(chat_id, page_token.as_deref()).await?;
    for item in &items {
      members.push(ChatMember {
        open_id: item["member_id"].as_str().context("a chat member has no member_id")?.to_string(),
        name: item["name"].as_str().unwrap_or_default().to_string(),
      });
    }
    match next_page_token {
      Some(token) => page_token = Some(token),
      None => return Ok(members),
    }
  }
}

/// The member directory of `chat_id` for one batch of sender labels.
pub async fn member_directory(
  client: &FeishuClient,
  chat_id: &str,
) -> anyhow::Result<Arc<Vec<ChatMember>>> {
  Ok(Arc::new(chat_members_all(client, chat_id).await?))
}

/// The name `open_id`'s member entry carries, when the member is in `members` and names one.
pub fn name_of<'a>(members: &'a [ChatMember], open_id: &str) -> Option<&'a str> {
  members
    .iter()
    .find(|member| member.open_id == open_id)
    .map(|member| member.name.as_str())
    .filter(|name| !name.is_empty())
}

/// What one batch of messages' sender labels resolve through: the group directory (None when it could not be read),
/// the operator aliases, the app id, and the bot's name (None when it could not be read or is empty).
pub struct LabelContext {
  pub members: Option<Arc<Vec<ChatMember>>>,
  pub allowed: BTreeMap<String, String>,
  pub app_id: String,
  pub bot_name: Option<String>,
}

impl LabelContext {
  /// Fetch the context of `messages`: the member directory of the chat their metadata names (None when unreadable),
  /// and the bot's name when a message is the bot's own post (None when unreadable or unnamed). Labels fall back to
  /// aliases or ids when the member list cannot be read for this batch.
  pub async fn fetch(
    client: &FeishuClient,
    messages: &[ThreadMessage],
    allowed: BTreeMap<String, String>,
    app_id: String,
  ) -> Self {
    let chat_id = if messages.iter().any(|message| message.user.is_some()) {
      chat_id_of(messages)
    } else {
      None
    };
    let members = match chat_id {
      Some(chat_id) => match member_directory(client, &chat_id).await {
        Ok(directory) => Some(directory),
        Err(error) => {
          tracing::warn!(event = "feishu_member_directory_unresolved", chat_id, error = %error);
          None
        }
      },
      None => None,
    };
    let bot_name = if wants_bot_name(messages, &app_id) {
      match client.bot_info().await {
        Ok(info) => Some(info.app_name).filter(|name| !name.is_empty()),
        Err(error) => {
          tracing::warn!(event = "feishu_bot_name_unresolved", error = %error);
          None
        }
      }
    } else {
      None
    };
    Self { members, allowed, app_id, bot_name }
  }

  /// The label of `message`'s sender: a member's real name, the operator alias, the open id; the bot's name on its
  /// own posts, the app id on another app's. None when the message names no sender.
  pub fn label(&self, message: &ThreadMessage) -> Option<String> {
    if let Some(open_id) = message.user.as_deref() {
      if let Some(name) = self.members.as_deref().and_then(|members| name_of(members, open_id)) {
        return Some(name.to_string());
      }
      return Some(self.allowed.get(open_id).cloned().unwrap_or_else(|| open_id.to_string()));
    }
    let bot_id = message.bot_id.as_deref()?;
    if bot_id == self.app_id {
      return Some(self.bot_name.clone().unwrap_or_else(|| bot_id.to_string()));
    }
    Some(bot_id.to_string())
  }
}

/// The group directory one `feishu read` resolves senders and lists through: the operator aliases, the members (empty
/// when the member read failed), the bot's identity (None when the bot read failed), and the app id of the bot's own
/// posts.
pub struct GroupDirectory<'a> {
  pub allowed: &'a BTreeMap<String, String>,
  pub members: Vec<ChatMember>,
  pub bot: Option<BotInfo>,
  pub app_id: String,
}

/// The directory of `chat_id` for one read: its members and the bot's identity, each read best-effort so a minimal
/// answer still serves the read.
pub async fn directory<'a>(
  client: &FeishuClient,
  chat_id: &str,
  allowed: &'a BTreeMap<String, String>,
  app_id: String,
) -> GroupDirectory<'a> {
  let members = match chat_members_all(client, chat_id).await {
    Ok(members) => members,
    Err(error) => {
      tracing::warn!(event = "feishu_read_members_unresolved", chat_id, error = %error);
      Vec::new()
    }
  };
  let bot = match client.bot_info().await {
    Ok(bot) => Some(bot),
    Err(error) => {
      tracing::warn!(event = "feishu_read_bot_unresolved", chat_id, error = %error);
      None
    }
  };
  GroupDirectory { allowed, members, bot, app_id }
}

impl GroupDirectory<'_> {
  /// The `person` of a message: a group member's real name, else the operator alias of a listed person; the bot's app
  /// name on the bot's own posts. None when nothing names the author.
  pub fn person(&self, message: &ThreadMessage) -> Option<String> {
    if let Some(open_id) = message.user.as_deref() {
      return name_of(&self.members, open_id)
        .map(str::to_string)
        .or_else(|| self.allowed.get(open_id).cloned());
    }
    if message.bot_id.as_deref() == Some(self.app_id.as_str()) {
      return self.bot.as_ref().map(|bot| bot.app_name.clone()).filter(|name| !name.is_empty());
    }
    None
  }

  /// The `members` array of a read: each member's open id and group name, its operator flag, and its configured alias
  /// when one exists and differs from the name.
  pub fn members_json(&self) -> Value {
    Value::Array(
      self
        .members
        .iter()
        .map(|member| {
          let mut entry = json!({
            "open_id": member.open_id,
            "name": member.name,
            "operator": self.allowed.contains_key(&member.open_id),
          });
          if let Some(alias) = self.allowed.get(&member.open_id)
            && alias != &member.name
          {
            entry["alias"] = json!(alias);
          }
          entry
        })
        .collect(),
    )
  }

  /// The `bot` object of a read: the app id, the bot's open id and its name; null when the bot read failed.
  pub fn bot_json(&self) -> Value {
    match &self.bot {
      Some(bot) => {
        json!({"app_id": self.app_id, "open_id": bot.open_id, "name": bot.app_name})
      }
      None => Value::Null,
    }
  }

  /// The bot's name for the existing `bot_name` read field, null when its bot-info lookup failed.
  pub fn bot_name_json(&self) -> Value {
    self.bot.as_ref().map_or(Value::Null, |bot| json!(bot.app_name))
  }
}

/// The chat id `messages` name in their metadata, when they carry one: the chat whose directory their labels resolve
/// through. A batch of one thread's messages names one chat.
pub fn chat_id_of(messages: &[ThreadMessage]) -> Option<String> {
  messages
    .iter()
    .find_map(|message| message.metadata.as_ref()?.get(CHAT_ID)?.as_str().map(str::to_string))
}

/// Whether any message is a post of the bot's own app: the one case a label needs the bot's name for.
pub fn wants_bot_name(messages: &[ThreadMessage], app_id: &str) -> bool {
  messages.iter().any(|message| message.user.is_none() && message.bot_id.as_deref() == Some(app_id))
}

#[cfg(test)]
mod tests {
  use charliebot_compat::http_client;
  use serde_json::json;

  use super::*;
  use crate::platforms::feishu::test_support::{Answer, serve};

  const CHAT: &str = "oc_synthetic_members";
  const MEMBER: &str = "ou_synthetic_member";
  const OTHER: &str = "ou_synthetic_other";

  fn client(base_url: &str, app_id: &str) -> FeishuClient {
    let http =
      http_client::client(&http_client::Settings::from_env()).expect("the HTTP client builds");
    FeishuClient::new(http, base_url, app_id, "synthetic-secret")
  }

  fn member(open_id: &str) -> serde_json::Value {
    json!({"member_id": open_id, "member_id_type": "open_id", "name": "synthetic"})
  }

  #[tokio::test]
  async fn every_page_of_the_member_list_is_read() {
    let stub = serve(|request| {
      if request.target.contains("page_token=p2") {
        Answer::json(json!({"code": 0, "data": {"items": [member(OTHER)], "has_more": false}}))
      } else {
        Answer::json(json!({"code": 0, "data": {"items": [member(MEMBER)], "has_more": true, "page_token": "p2"}}))
      }
    })
    .await;
    let members =
      chat_members_all(&client(&stub.base_url, "cli_members_paging"), CHAT).await.unwrap();
    assert_eq!(
      members.iter().map(|member| member.open_id.as_str()).collect::<Vec<_>>(),
      [MEMBER, OTHER]
    );
    let requests = stub.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
      requests[0].target,
      "/open-apis/im/v1/chats/oc_synthetic_members/members?member_id_type=open_id&page_size=50"
    );
    assert!(requests[1].target.contains("page_token=p2"));
  }

  #[tokio::test]
  async fn a_member_list_error_fails_the_read() {
    let stub = serve(|_| Answer::json(json!({"code": 99991672, "msg": "no permission"}))).await;
    assert!(chat_members_all(&client(&stub.base_url, "cli_members_error"), CHAT).await.is_err());
  }
}
