//! The Feishu intake of listened places: the group messages that reach a listened group or topic, the `@` a listened
//! place takes, and the catch-up of a group's listener on connect and on reopen. The decision, the store, the batch wake
//! and the read points are the chat-threads listener's; this module reads Feishu's events and its message lists.
//!
//! A group's messages belong to the group's listener: a top-level message is the root of its own topic, and a reply
//! belongs to the topic its root names. A topic's listener, when one exists, takes its replies first.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use charliebot_chat_threads::listener::arrival;
use charliebot_chat_threads::listener::backfill::{self, BACKFILL_WINDOW_MILLIS};
use charliebot_chat_threads::listener::mention;
use charliebot_chat_threads::listener::place::split_key;
use charliebot_chat_threads::thread_base::{ThreadAdapter, ThreadReplyError, archived_for_follow};
use charliebot_chat_threads::thread_entry::ThreadMessage;
use charliebot_registry::FeatureContext;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};

use crate::adapter::{self, Bot, FeishuThreadAdapter, composite_id, rfc3339_of_millis};
use crate::api_base::api_base_of;
use crate::client::{FeishuClient, PAGE_SIZE, Page};
use crate::event::Inbound;
use crate::event::Message;
use crate::fields::{CHAT_ID, CREATE_TIME, MESSAGE_ID, ROOT_ID, THREAD_ID};
use crate::owners;
use crate::thread_contract::FEISHU;

/// The message of a gateway event as the listener reads it: its composite id, its sender (a person, or a bot's app), and
/// the text it shows. Every person of a group is eligible, as the group's summon rule already reads it.
fn gateway_thread_message(message: &Message) -> anyhow::Result<ThreadMessage> {
  Ok(ThreadMessage {
    id: composite_id(&message.create_time, &message.message_id),
    user: (!message.bot).then(|| message.sender_id.clone()),
    text: message.text.clone().unwrap_or_default(),
    created_at: Some(rfc3339_of_millis(&message.create_time)?),
    metadata: Some(
      json!({(MESSAGE_ID): message.message_id, (CHAT_ID): message.chat_id, (THREAD_ID): message.thread_id}),
    ),
    bot_id: message.bot.then(|| message.sender_id.clone()),
    eligible: !message.bot,
  })
}

/// The origin of a message's topic, keyed by its root, and whether the message is a reply in that topic. A top-level
/// message is its own root.
fn origin_of_message(message: &Message) -> anyhow::Result<(Value, bool)> {
  let root = message.thread_root()?;
  let origin = json!({
    "tenant_key": message.tenant_key,
    "chat_id": message.chat_id,
    "root_id": root,
    "thread_id": message.thread_id,
  });
  Ok((origin, message.thread_id.is_some()))
}

/// Whether a group a listened place names has any listener at all: the check that keeps an unlistened group from
/// reading anything.
fn any_listener(features: &FeatureContext) -> anyhow::Result<bool> {
  let home = arrival::home_of(features)?;
  Ok(!listener_files::list_listeners(&home, FEISHU.name)?.is_empty())
}

/// The acceptance of one group message that is not a summon: a listened place takes it. Returns the session that took
/// it, or None when no listened place takes it.
pub async fn accept_message(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  message: &Message,
) -> anyhow::Result<Option<String>> {
  if !any_listener(features)? {
    return Ok(None);
  }
  let (origin, is_reply) = origin_of_message(message)?;
  let thread = gateway_thread_message(message)?;
  Ok(backfill::accept_arrival(adapter, features, &origin, is_reply, &thread).await?)
}

/// The acceptance of one person's `@` in a listened place: the mention lands in the listening session, and starts its
/// round at once (`mention::take_mention`). Returns the session, or None when no listened place names the mention's
/// topic or group, so the summon path takes it.
pub async fn accept_mention(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  message: &Message,
) -> anyhow::Result<Option<String>> {
  if !any_listener(features)? {
    return Ok(None);
  }
  let (origin, is_reply) = origin_of_message(message)?;
  let Some(target) = arrival::resolve(features, &FEISHU, &origin, is_reply)? else {
    return Ok(None);
  };
  let thread = gateway_thread_message(message)?;
  mention::take_mention(adapter, features, &target, &origin, &thread, true).await?;
  Ok(Some(target.session_id))
}

/// Connect-time catch-up of every listened place of Feishu: the topic listeners through `backfill`, then each group
/// listener through its message list. Returns the count of places that landed messages.
pub async fn backfill_on_connect(features: &Arc<FeatureContext>, client: FeishuClient) -> anyhow::Result<usize> {
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(FeishuThreadAdapter::with_client(Bot::new(Arc::clone(features), api_base_of(features)), client.clone()));
  let mut places = backfill::catch_up_listened_threads(&adapter, features).await?;
  let home = arrival::home_of(features)?;
  for (key, file) in listener_files::list_listeners(&home, FEISHU.name)? {
    if (FEISHU.listener.origin_of_key)(&key).is_some() {
      continue;
    }
    if catch_up_chat(&client, &adapter, features, &key, &file).await? > 0 {
      places += 1;
    }
  }
  Ok(places)
}

/// The catch-up of one reopened session's listened Feishu place, topic or group. A session that listens to no Feishu
/// place does nothing.
pub async fn catch_up_session(features: &Arc<FeatureContext>, session_id: &str) -> anyhow::Result<()> {
  let home = arrival::home_of(features)?;
  let Some((key, file)) = listener_files::listener_of_session(&home, FEISHU.name, session_id)? else {
    return Ok(());
  };
  let bot = Bot::new(Arc::clone(features), api_base_of(features));
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::new(bot.clone()));
  if (FEISHU.listener.origin_of_key)(&key).is_some() {
    backfill::catch_up_reopened_thread(&adapter, features, session_id).await?;
    return Ok(());
  }
  let client = bot.client()?;
  catch_up_chat(&client, &adapter, features, &key, &file).await?;
  Ok(())
}

/// The catch-up of one group listener. The group's messages newer than the window floor are walked newest first, and the
/// ones after their read point land (`accept_arrival` keeps the read points). Each topic a reply in the window belongs to
/// catches up from its own read point, as do the topics the file holds read points for. The window is the last 7 days,
/// widened to the group's read point when that is older. Returns the count of messages landed.
async fn catch_up_chat(
  client: &FeishuClient,
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  key: &str,
  file: &ListenerFile,
) -> Result<usize, ThreadReplyError> {
  let Some(meta) = features.store.get_session(&file.session_id).await? else {
    return Ok(0);
  };
  if archived_for_follow(features, &meta).await? {
    tracing::info!(event = "feishu_follow_skipped_archived", session = %file.session_id, place = key);
    return Ok(0);
  }
  let parts = split_key(key, 2)
    .ok_or_else(|| ThreadReplyError::failure(format!("the Feishu chat listener key {key} names no chat")))?;
  let (tenant_key, chat_id) = (parts[0], parts[1]);
  let now_millis = (UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000) as i64;
  let window_start = now_millis - BACKFILL_WINDOW_MILLIS;
  let floor_millis = file
    .read_points
    .get("")
    .and_then(|point| FEISHU.id_key.epoch_millis(point))
    .map_or(window_start, |point| point.min(window_start));
  // The group's messages newest first: the walk stops at the first message older than the floor.
  let mut window: Vec<Value> = Vec::new();
  let mut page_token: Option<String> = None;
  'walk: loop {
    let Page { items, next_page_token } =
      client.chat_messages(chat_id, PAGE_SIZE, page_token.as_deref()).await.map_err(ThreadReplyError::failure)?;
    for item in items {
      let created = item
        .get(CREATE_TIME)
        .and_then(Value::as_str)
        .and_then(|millis| millis.parse::<i64>().ok())
        .ok_or_else(|| ThreadReplyError::failure("a Feishu chat message names no create_time"))?;
      if created < floor_millis {
        break 'walk;
      }
      window.push(item);
    }
    match next_page_token {
      Some(token) => page_token = Some(token),
      None => break,
    }
  }
  let mut landed = 0;
  let mut topics = BTreeSet::new();
  // Oldest first, so a topic's replies and a group's posts land in the order they were sent.
  let oldest_first = window.iter().rev();
  for item in oldest_first {
    let message_id = text_of(item, MESSAGE_ID)?;
    let root = item.get(ROOT_ID).and_then(Value::as_str).filter(|root| !root.is_empty()).unwrap_or(message_id);
    let thread_id = item.get(THREAD_ID).and_then(Value::as_str).filter(|id| !id.is_empty());
    if root != message_id {
      topics.insert(root.to_string());
      continue;
    }
    let origin = json!({"tenant_key": tenant_key, "chat_id": chat_id, "root_id": root, "thread_id": thread_id});
    let thread = adapter::thread_message(item).map_err(ThreadReplyError::failure)?;
    if backfill::accept_arrival(adapter, features, &origin, false, &thread).await?.is_some() {
      landed += 1;
    }
  }
  topics.extend(file.read_points.keys().filter(|point| !point.is_empty()).cloned());
  for topic in topics {
    let origin = json!({"tenant_key": tenant_key, "chat_id": chat_id, "root_id": topic, "thread_id": Value::Null});
    // A topic with its own listener is that listener's to catch up; only the group's own topics catch up here.
    let Some(target) = arrival::resolve(features, &FEISHU, &origin, true)? else {
      continue;
    };
    if target.key != key {
      continue;
    }
    landed += backfill::catch_up_target(adapter, features, &target, &origin).await?;
  }
  Ok(landed)
}

/// A string field of a list item, which a listed message always names.
fn text_of<'a>(item: &'a Value, field: &str) -> Result<&'a str, ThreadReplyError> {
  item
    .get(field)
    .and_then(Value::as_str)
    .ok_or_else(|| ThreadReplyError::failure(format!("a Feishu message has no {field}")))
}

/// The routing of one parsed event to the shared core. A group message reaches the listened place it names. A person's
/// `@` is taken by a listened place first; otherwise it opens or reattaches the session, once the group has a listed
/// person among its members. Returns the session the event reached, or None when no session took it.
pub async fn route_inbound(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  client: &FeishuClient,
  allowed: &BTreeMap<String, String>,
  inbound: Inbound,
) -> anyhow::Result<Option<String>> {
  match inbound {
    Inbound::Drop(_) => Ok(None),
    Inbound::Listened(message) => accept_message(adapter, features, &message).await,
    Inbound::Summon(message) => {
      if let Some(session) = accept_mention(adapter, features, &message).await? {
        return Ok(Some(session));
      }
      if !owners::chat_has_owner(client, allowed, &message.chat_id).await? {
        return Ok(None);
      }
      adapter::accept_summon(adapter, features, &message).await
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_gateway_bot_post_is_marked_by_its_app_and_is_not_eligible_as_a_person() {
    let message = Message {
      tenant_key: "tk_synthetic".into(),
      chat_id: "oc_synthetic".into(),
      message_id: "om_bot".into(),
      root_id: None,
      thread_id: None,
      create_time: "1700000000000".into(),
      sender_id: "cli_synthetic_alert".into(),
      bot: true,
      mentions: Vec::new(),
      text: Some("alert".into()),
    };
    let thread = gateway_thread_message(&message).unwrap();
    assert_eq!(thread.bot_id.as_deref(), Some("cli_synthetic_alert"));
    assert_eq!(thread.user, None);
    assert!(!thread.eligible);
    assert_eq!(thread.id, "1700000000000-om_bot");
  }
}
