//! The operator's direct-message place on Feishu: the one-to-one chat between the bot and the first
//! `feishu.allowed_users` entry. A place there is one reply chain: its root is the bot's first message, and every
//! answer names that root in `root_id`.
//!
//! A DM origin spells its chat id as `<chat_id>.dm`, so the ordinary listener key `<tenant>-<chat_id>.dm-<root>` shows
//! the kind of place without a platform call. Every platform call takes the chat id without the suffix
//! (`api_chat_id`).

use anyhow::Context;
use charliebot_services::FeatureContext;
use serde_json::Value;

use crate::platforms::feishu::client::{FeishuClient, PAGE_SIZE, Page};
use crate::platforms::feishu::config::FeishuConfig;
use crate::platforms::feishu::fields::{
  CREATE_TIME, MESSAGE_ID, ROOT_ID, SENDER, SENDER_TYPE, THREAD_ID,
};
use crate::platforms::feishu::package::NAME;

const DM_SUFFIX: &str = ".dm";

/// The most pages of the one-to-one chat one chain read walks, newest first.
const CHAIN_PAGE_LIMIT: usize = 10;

/// The chat id a DM origin carries for the chat `chat_id`.
pub fn dm_chat_id(chat_id: &str) -> String {
  format!("{chat_id}{DM_SUFFIX}")
}

/// Whether an origin's or address's chat id names a DM place.
pub fn is_dm_chat_id(chat_id: &str) -> bool {
  chat_id.ends_with(DM_SUFFIX)
}

/// The chat id the Open API knows.
pub fn api_chat_id(chat_id: &str) -> &str {
  chat_id.strip_suffix(DM_SUFFIX).unwrap_or(chat_id)
}

/// The operator a session's direct message goes to: the first `allowed_users` entry in the config's order.
pub fn operator(features: &FeatureContext) -> anyhow::Result<Option<String>> {
  let config = features.config.get().context("load config")?;
  Ok(config.section::<FeishuConfig>(NAME).allowed_users.keys().next().cloned())
}

/// The messages of the chain `root_id` in the one-to-one chat `chat_id`, as the list items Feishu returns, oldest
/// first: the root, the replies that name it, and the topic messages when a reply opened a topic on the root. The walk
/// ends at the root's creation time or after `CHAIN_PAGE_LIMIT` pages, which keeps the newest messages.
pub async fn chain_items(
  client: &FeishuClient,
  chat_id: &str,
  root_id: &str,
) -> anyhow::Result<Vec<Value>> {
  let root = client.message(root_id).await?;
  let root_created = millis_of(&root)?;
  let mut newest_first = Vec::new();
  let mut page_token: Option<String> = None;
  let mut pages = 0;
  'walk: loop {
    let Page { items, next_page_token } =
      client.chat_messages(chat_id, PAGE_SIZE, page_token.as_deref()).await?;
    pages += 1;
    for item in items {
      if millis_of(&item)? < root_created {
        break 'walk;
      }
      if item.get(ROOT_ID).and_then(Value::as_str) == Some(root_id) {
        newest_first.push(item);
      }
    }
    match next_page_token {
      Some(_) if pages == CHAIN_PAGE_LIMIT => {
        tracing::warn!(event = "feishu_dm_chain_truncated", chat = chat_id, root = root_id, pages);
        break;
      }
      Some(token) => page_token = Some(token),
      None => break,
    }
  }
  if let Some(thread_id) = root.get(THREAD_ID).and_then(Value::as_str).filter(|id| !id.is_empty()) {
    let mut page_token: Option<String> = None;
    for _ in 0..CHAIN_PAGE_LIMIT {
      let Page { items, next_page_token } =
        client.thread_messages(thread_id, page_token.as_deref()).await?;
      for item in items {
        let id = item.get(MESSAGE_ID);
        if id != root.get(MESSAGE_ID) && newest_first.iter().all(|seen| seen.get(MESSAGE_ID) != id)
        {
          newest_first.push(item);
        }
      }
      match next_page_token {
        Some(token) => page_token = Some(token),
        None => break,
      }
    }
  }
  newest_first.push(root);
  let mut chain = newest_first
    .into_iter()
    .map(|item| Ok((millis_of(&item)?, item)))
    .collect::<anyhow::Result<Vec<_>>>()?;
  chain.reverse();
  chain.sort_by_key(|(millis, _)| *millis);
  Ok(chain.into_iter().map(|(_, item)| item).collect())
}

/// Whether the chat `chat_id` is the bot's one-to-one chat with `operator`: no person but the operator has written in
/// its newest page. The `.dm` suffix on a place comes from the send to the operator or from their own event, so a
/// chat no person has written in yet is that chat.
pub async fn is_operators_chat(
  client: &FeishuClient,
  chat_id: &str,
  operator: &str,
) -> anyhow::Result<bool> {
  let Page { items, .. } = client.chat_messages(chat_id, PAGE_SIZE, None).await?;
  Ok(items.iter().all(|item| {
    let sender = &item[SENDER];
    sender[SENDER_TYPE].as_str() != Some("user") || sender["id"].as_str() == Some(operator)
  }))
}

fn millis_of(item: &Value) -> anyhow::Result<i64> {
  item
    .get(CREATE_TIME)
    .and_then(Value::as_str)
    .and_then(|millis| millis.parse().ok())
    .context("a Feishu message names no create_time")
}
