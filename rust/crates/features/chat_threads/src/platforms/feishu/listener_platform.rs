//! The Feishu listener's reads: the links a Feishu group or topic takes, and the reading of its place when a
//! listener attaches. A group's listener file key is `<tenant>-<chat>`; a topic's is `<tenant>-<chat>-<root>`, its
//! root message's id. The messages of a place are read by `intake`, which the long connection and the reopen call.

use anyhow::{Context, Result, anyhow};
use charliebot_compat::feishu_hosts::is_feishu_host;
use charliebot_services::FeatureContext;
use charliebot_services::listener::ResolvedPlace;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::platforms::feishu::adapter::{client_from, composite_id, topic_label};
use crate::platforms::feishu::api_base::api_base_of;
use crate::platforms::feishu::client::{FeishuClient, PAGE_SIZE, Page};
use crate::platforms::feishu::fields::{CREATE_TIME, MESSAGE_ID, ROOT_ID, TENANT_KEY};
use crate::platforms::feishu::operator_dm::chain_items;
use crate::platforms::feishu::thread_contract::FEISHU;

/// Resolves a Feishu link into the place it names and reads that place from Feishu. None when the link is not a Feishu
/// link.
pub(crate) fn resolve_link<'a>(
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

/// The ids a Feishu link names: the chat (`oc_…`) and, when the link names one, the message (`om_…`) whose topic it is.
#[derive(Debug, PartialEq, Eq)]
struct FeishuLink {
  chat_id: String,
  message_id: Option<String>,
}

/// The Feishu link's ids, read from its path and query on a Feishu or Lark host
/// (`charliebot_compat::feishu_hosts`). None when the link is not on one of those hosts. A Feishu link that names no
/// chat is an error. A thread id (`omt_`) without a message id (`om_`) is also an error because
/// a missing message id would select the whole group.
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
    return Some(Err(anyhow!(
      "the Feishu link names no chat: it has no oc_ chat id in its path or query"
    )));
  };
  if message_id.is_none() && tokens.iter().any(|token| is_id(token, "omt_")) {
    return Some(Err(anyhow!(
      "the Feishu link names a thread (omt_) but lacks an om_ root message id. \
       Provide a link containing the om_ root message id."
    )));
  }
  Some(Ok(FeishuLink { chat_id, message_id }))
}

/// Whether a link token is an id of the given prefix: the prefix and at least one id character.
fn is_id(token: &str, prefix: &str) -> bool {
  token.strip_prefix(prefix).is_some_and(|rest| {
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
  })
}

/// Read the place from Feishu: the group's name and tenant, and the newest message in the group or in the topic the
/// link
/// names. A topic's key and read point are its root message's id; a topic with no reply has its root as the newest.
async fn read_place(features: &FeatureContext, link: FeishuLink) -> Result<ResolvedPlace> {
  let client = client_from(features, &api_base_of(features))?;
  let chat = client
    .chat(&link.chat_id)
    .await
    .with_context(|| format!("read Feishu chat {}", link.chat_id))?;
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
      let item = client
        .message(&message_id)
        .await
        .with_context(|| format!("read Feishu message {message_id}"))?;
      let root = item
        .get(ROOT_ID)
        .and_then(|root| root.as_str())
        .filter(|root| !root.is_empty())
        .unwrap_or(&message_id);
      // The read point covers what the place's reads return, plain quote replies to the root included.
      let newest = newest_of(&chain_items(&client, &link.chat_id, root).await?)?;
      Ok(ResolvedPlace {
        key: format!("{tenant}-{}-{root}", link.chat_id),
        read_key: root.to_string(),
        label: topic_label(name, root),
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

/// The newest composite id of a list of messages, or None for an empty list.
fn newest_of(items: &[Value]) -> Result<Option<String>> {
  let mut newest: Option<String> = None;
  for item in items {
    let create_time = item
      .get(CREATE_TIME)
      .and_then(|value| value.as_str())
      .context("a Feishu message names no create_time")?;
    let message_id = item
      .get(MESSAGE_ID)
      .and_then(|value| value.as_str())
      .context("a Feishu message names no message_id")?;
    let composite = composite_id(create_time, message_id);
    if newest
      .as_deref()
      .is_none_or(|known| FEISHU.id_key.key(&composite) > FEISHU.id_key.key(known))
    {
      newest = Some(composite);
    }
  }
  Ok(newest)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_thread_without_a_message_id_cannot_select_the_whole_group() {
    for host in ["applink.feishu.cn", "applink.larkoffice.com"] {
      let link = format!(
        "https://{host}/client/thread/open?open_chat_id=oc_abc123&open_thread_id=omt_xyz789"
      );
      let error = parse_link(&link).unwrap().unwrap_err().to_string();
      assert!(error.contains("omt_") && error.contains("om_"), "{error}");
    }
  }

  #[test]
  fn a_thread_with_a_message_id_selects_the_topic_and_a_bare_prefix_keeps_the_group() {
    let base =
      "https://applink.feishu.cn/client/thread/open?open_chat_id=oc_abc123&open_thread_id=";
    assert_eq!(
      parse_link(&format!("{base}omt_xyz789&messageId=om_def456")).unwrap().unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: Some("om_def456".to_string()) }
    );
    assert_eq!(
      parse_link(&format!("{base}omt_")).unwrap().unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: None }
    );
  }

  #[test]
  fn a_group_link_names_its_chat_and_a_message_link_names_its_topic() {
    assert_eq!(
      parse_link("https://ws.feishu.cn/messenger/?openChatId=oc_abc123").unwrap().unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: None }
    );
    assert_eq!(
      parse_link("https://ws.feishu.cn/messenger/?openChatId=oc_abc123&messageId=om_def456")
        .unwrap()
        .unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: Some("om_def456".to_string()) }
    );
  }

  #[test]
  fn a_larkoffice_link_names_its_chat() {
    assert_eq!(
      parse_link("https://larkoffice.com/messenger/?openChatId=oc_abc123").unwrap().unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: None }
    );
    assert_eq!(
      parse_link(
        "https://ws.larkoffice.com:443/messenger/?openChatId=oc_abc123&messageId=om_def456"
      )
      .unwrap()
      .unwrap(),
      FeishuLink { chat_id: "oc_abc123".to_string(), message_id: Some("om_def456".to_string()) }
    );
  }

  #[test]
  fn a_link_off_the_feishu_hosts_names_no_place() {
    assert!(parse_link("https://example.com/messenger/?openChatId=oc_abc123").is_none());
    assert!(parse_link("https://feishu.cn.example.com/messenger/?openChatId=oc_abc123").is_none());
    assert!(parse_link("https://notfeishu.cn/messenger/?openChatId=oc_abc123").is_none());
    assert!(parse_link("https://notlarkoffice.com/messenger/?openChatId=oc_abc123").is_none());
  }

  #[test]
  fn a_feishu_link_without_a_chat_id_is_refused_by_name() {
    let error =
      parse_link("https://ws.feishu.cn/messenger/?openChatId=xx_abc123").unwrap().unwrap_err();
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
