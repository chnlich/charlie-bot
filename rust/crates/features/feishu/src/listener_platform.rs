//! The Feishu listener hook: the links a Feishu group or topic takes, and the reading of its place when a listener attaches.
//! A group's listener file key is `<tenant>-<chat>`; a topic's is `<tenant>-<chat>-<root>`, its root message's id. The
//! messages of a place are read by `listener_intake`, which the long connection and the reopen call.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use charliebot_chat_threads::thread_entry::follow_wake_label;
use charliebot_registry::FeatureContext;
use charliebot_registry::listener::{ListenerPlace, ListenerPlatform, ResolvedPlace};
use futures_util::future::BoxFuture;

use crate::adapter::{client_from, composite_id};
use crate::api_base::api_base_of;
use crate::client::{FeishuClient, PAGE_SIZE, Page};
use crate::config::FeishuConfig;
use crate::fields::{CREATE_TIME, MESSAGE_ID, ROOT_ID, TENANT_KEY, THREAD_ID};
use crate::package::NAME;
use crate::thread_contract::{FEISHU, FOLLOW_TRIGGER_PREFIX};

/// The Feishu listener hook, registered under `feishu`.
pub struct FeishuListenerPlatform;

impl ListenerPlatform for FeishuListenerPlatform {
  fn place(&self) -> &'static ListenerPlace {
    &FEISHU.listener
  }

  fn origin_field(&self) -> &'static str {
    FEISHU.origin_field
  }

  fn watermark_field(&self) -> &'static str {
    FEISHU.watermark_field
  }

  fn resolve_link<'a>(
    &'a self,
    features: &'a FeatureContext,
    link: &'a str,
  ) -> BoxFuture<'a, Option<Result<ResolvedPlace>>> {
    Box::pin(async move {
      let parsed = parse_link(link)?;
      Some(match parsed {
        Ok(link) => read_place(features, link).await,
        Err(error) => Err(error),
      })
    })
  }

  fn wake_prefix(&self) -> &'static str {
    FOLLOW_TRIGGER_PREFIX
  }

  fn wake_label(&self) -> String {
    follow_wake_label(&FEISHU)
  }

  fn session_reopened<'a>(
    &'a self,
    features: &'a Arc<FeatureContext>,
    session_id: &'a str,
  ) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move { crate::listener_intake::catch_up_session(features, session_id).await })
  }

  fn is_operator(&self, features: &FeatureContext, sender: &str) -> Result<bool> {
    let config = features.config.get().context("load config")?;
    Ok(config.section::<FeishuConfig>(NAME).allowed_users.contains_key(sender))
  }
}

/// The ids a Feishu link names: the chat (`oc_…`) and, when the link names one, the message (`om_…`) whose topic it is.
#[derive(Debug, PartialEq, Eq)]
struct FeishuLink {
  chat_id: String,
  message_id: Option<String>,
}

/// The Feishu link's ids, read from its path and query on a Feishu host (`feishu.cn` or `larksuite.com`). None when the
/// link is not on one of those hosts. A Feishu link that names no chat is an error that names what is missing.
fn parse_link(link: &str) -> Option<Result<FeishuLink>> {
  let link = link.trim();
  let rest = link.strip_prefix("https://").or_else(|| link.strip_prefix("http://"))?;
  let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
  if !is_feishu_host(host) {
    return None;
  }
  let tokens: Vec<&str> = path.split(['/', '?', '&', '=', '#']).collect();
  let chat_id = tokens.iter().find(|token| is_id(token, "oc_")).map(|token| token.to_string());
  let message_id = tokens.iter().find(|token| is_id(token, "om_")).map(|token| token.to_string());
  let Some(chat_id) = chat_id else {
    return Some(Err(anyhow!("the Feishu link names no chat: it has no oc_ chat id in its path or query")));
  };
  Some(Ok(FeishuLink { chat_id, message_id }))
}

/// Whether a host is a Feishu or Lark host, with or without a subdomain, and an optional port.
fn is_feishu_host(host: &str) -> bool {
  let host = host.split(':').next().unwrap_or(host);
  ["feishu.cn", "larksuite.com"].iter().any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

/// Whether a link token is an id of the given prefix: the prefix and at least one id character.
fn is_id(token: &str, prefix: &str) -> bool {
  token
    .strip_prefix(prefix)
    .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// Read the place from Feishu: the group's name and tenant, and the newest message in the group or in the topic the link
/// names. A topic's key and read point are its root message's id. A message with no topic has no newest message yet.
async fn read_place(features: &FeatureContext, link: FeishuLink) -> Result<ResolvedPlace> {
  let client = client_from(features, &api_base_of(features))?;
  let chat = client.chat(&link.chat_id).await.with_context(|| format!("read Feishu chat {}", link.chat_id))?;
  let tenant = chat[TENANT_KEY].as_str().context("the Feishu chat names no tenant_key")?;
  let name = chat["name"].as_str().context("the Feishu chat names no name")?;
  match link.message_id {
    None => Ok(ResolvedPlace {
      key: format!("{tenant}-{}", link.chat_id),
      read_key: String::new(),
      label: format!("Feishu {name}"),
      newest: newest_in_group(&client, &link.chat_id).await?,
    }),
    Some(message_id) => {
      let item = client.message(&message_id).await.with_context(|| format!("read Feishu message {message_id}"))?;
      let root =
        item.get(ROOT_ID).and_then(|root| root.as_str()).filter(|root| !root.is_empty()).unwrap_or(&message_id);
      let newest = match item.get(THREAD_ID).and_then(|thread| thread.as_str()).filter(|thread| !thread.is_empty()) {
        Some(thread) => newest_in_topic(&client, thread).await?,
        None => None,
      };
      Ok(ResolvedPlace {
        key: format!("{tenant}-{}-{root}", link.chat_id),
        read_key: root.to_string(),
        label: format!("Feishu {name} topic {root}"),
        newest,
      })
    }
  }
}

/// The newest composite id among the group's newest page of messages (`chat_messages` lists newest first).
async fn newest_in_group(client: &FeishuClient, chat_id: &str) -> Result<Option<String>> {
  let Page { items, .. } = client.chat_messages(chat_id, PAGE_SIZE, None).await?;
  newest_of(&items)
}

/// The newest composite id among every message of a topic, read through its pages.
async fn newest_in_topic(client: &FeishuClient, thread_id: &str) -> Result<Option<String>> {
  let mut newest: Option<String> = None;
  let mut page_token: Option<String> = None;
  loop {
    let Page { items, next_page_token } = client.thread_messages(thread_id, page_token.as_deref()).await?;
    if let Some(page_newest) = newest_of(&items)?
      && newest.as_deref().is_none_or(|known| FEISHU.id_key.key(&page_newest) > FEISHU.id_key.key(known))
    {
      newest = Some(page_newest);
    }
    match next_page_token {
      Some(token) => page_token = Some(token),
      None => return Ok(newest),
    }
  }
}

/// The newest composite id of a list of messages, or None for an empty list.
fn newest_of(items: &[serde_json::Value]) -> Result<Option<String>> {
  let mut newest: Option<String> = None;
  for item in items {
    let create_time =
      item.get(CREATE_TIME).and_then(|value| value.as_str()).context("a Feishu message names no create_time")?;
    let message_id =
      item.get(MESSAGE_ID).and_then(|value| value.as_str()).context("a Feishu message names no message_id")?;
    let composite = composite_id(create_time, message_id);
    if newest.as_deref().is_none_or(|known| FEISHU.id_key.key(&composite) > FEISHU.id_key.key(known)) {
      newest = Some(composite);
    }
  }
  Ok(newest)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_group_link_names_its_chat_and_a_message_link_names_its_topic() {
    assert_eq!(
      parse_link("https://ws.feishu.cn/messenger/?openChatId=oc_abc123").unwrap().unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: None }
    );
    assert_eq!(
      parse_link("https://ws.feishu.cn/messenger/?openChatId=oc_abc123&messageId=om_def456").unwrap().unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: Some("om_def456".to_string()) }
    );
  }

  #[test]
  fn a_link_off_the_feishu_hosts_names_no_place() {
    assert!(parse_link("https://example.com/messenger/?openChatId=oc_abc123").is_none());
    assert!(parse_link("https://feishu.cn.example.com/messenger/?openChatId=oc_abc123").is_none());
  }

  #[test]
  fn a_feishu_link_without_a_chat_id_is_refused_by_name() {
    let error = parse_link("https://ws.feishu.cn/messenger/?openChatId=xx_abc123").unwrap().unwrap_err();
    assert!(error.to_string().contains("no oc_ chat id"), "{error}");
    assert!(parse_link("https://ws.feishu.cn/messenger/?openChatId=oc_").unwrap().is_err());
  }

  #[test]
  fn the_newest_of_a_page_is_its_latest_create_time_then_message_id() {
    let items = vec![
      serde_json::json!({"create_time": "1700000000000", "message_id": "om_b"}),
      serde_json::json!({"create_time": "1700000000500", "message_id": "om_a"}),
      serde_json::json!({"create_time": "1700000000500", "message_id": "om_c"}),
    ];
    assert_eq!(newest_of(&items).unwrap().as_deref(), Some("1700000000500-om_c"));
    assert_eq!(newest_of(&[]).unwrap(), None);
  }
}
