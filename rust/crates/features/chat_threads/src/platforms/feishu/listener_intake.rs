//! The Feishu intake of listened places: the group messages that reach a listened group or topic, the `@` a listened
//! place takes, and the catch-up of a group's listener on connect and on reopen. The decision, the store, the batch wake
//! and the read points are the chat-threads listener's; this module reads Feishu's events and its message lists.
//!
//! A group's messages belong to the group's listener: a top-level message is the root of its own topic, and a reply
//! belongs to the topic its root names. A topic's listener, when one exists, takes its replies first.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::listener::arrival;
use crate::listener::backfill;
use crate::listener::catch_up;
use crate::listener::catch_up_retry::{self, CatchUpRetry};
use crate::listener::clock;
use crate::listener::live;
use crate::listener::mention;
use crate::listener::operator_dm as shared_dm;
use crate::listener::operator_dm_unreceived::answer_unreceived;
use crate::listener::own_thread;
use crate::listener::place::split_key;
use crate::listener::reopen;
use crate::listener::session_place::places_of;
use crate::listener::skip_log::{self, Refusal};
use crate::thread_base::{ThreadAdapter, ThreadReplyError};
use crate::thread_entry::ThreadMessage;
use anyhow::Context;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files::{self, ListenerFile};
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::platforms::feishu::adapter::{
  self, Bot, FeishuThreadAdapter, composite_id, rfc3339_of_millis,
};
use crate::platforms::feishu::api_base::api_base_of;
use crate::platforms::feishu::client::{FeishuClient, PAGE_SIZE, Page};
use crate::platforms::feishu::event::Inbound;
use crate::platforms::feishu::event::Message;
use crate::platforms::feishu::fields::{
  CHAT_ID, CREATE_TIME, MESSAGE_ID, ROOT_ID, TENANT_KEY, THREAD_ID,
};
use crate::platforms::feishu::operator_dm;
use crate::platforms::feishu::thread_contract::FEISHU;

/// The message of a gateway event as the listener reads it: its composite id, its sender (a person, or a bot's app), and
/// the text it shows.
fn gateway_thread_message(message: &Message) -> anyhow::Result<ThreadMessage> {
  Ok(ThreadMessage {
    author_name: None,
    id: composite_id(&message.create_time, &message.message_id),
    user: (!message.bot).then(|| message.sender_id.clone()),
    text: message.text.clone().unwrap_or_default(),
    created_at: Some(rfc3339_of_millis(&message.create_time)?),
    metadata: Some(
      json!({(MESSAGE_ID): message.message_id, (CHAT_ID): message.chat_id, (THREAD_ID): message.thread_id}),
    ),
    bot_id: message.bot.then(|| message.sender_id.clone()),
  })
}

/// The origin of a message's topic, keyed by its root. A top-level message is its own root.
fn origin_of_message(message: &Message) -> anyhow::Result<Value> {
  let root = message.thread_root()?;
  let origin = json!({
    (TENANT_KEY): message.tenant_key,
    (CHAT_ID): message.chat_id,
    (ROOT_ID): root,
    (THREAD_ID): message.thread_id,
  });
  Ok(origin)
}

/// Log the refusal of an event whose sender is neither a person nor an app, at the group that listens to its chat. The
/// chat and message ids are read only when some place listens: an unlistened group reads nothing.
pub fn log_unknown_sender(features: &FeatureContext, event: &Value) -> anyhow::Result<()> {
  let home = arrival::home_of(features)?;
  if listener_files::listener_keys(&home, FEISHU.name)?.is_empty() {
    return Ok(());
  }
  let raw =
    event.get("event").and_then(|body| body.get("message")).context("the event has no message")?;
  let chat_id =
    raw.get(CHAT_ID).and_then(Value::as_str).context("the event message names no chat")?;
  let message_id =
    raw.get(MESSAGE_ID).and_then(Value::as_str).context("the event message has no id")?;
  if let Some((place, file)) = skip_log::listened_place(&home, &FEISHU, chat_id, None)? {
    skip_log::log(&FEISHU, &file.session_id, &place, message_id, Refusal::UnknownSender);
  }
  Ok(())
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
  handles: &Arc<Handles>,
  message: &Message,
) -> anyhow::Result<Option<String>> {
  let features = &handles.features;
  if !any_listener(features)? {
    return Ok(None);
  }
  let origin = origin_of_message(message)?;
  let thread = gateway_thread_message(message)?;
  Ok(live::accept_live(adapter, handles, &origin, &thread).await?)
}

/// The acceptance of one person's `@` in a listened place: the mention lands in the listening session, and starts its
/// round at once (`mention::take_mention`). Returns the session, or None when no listened place takes the mention
/// (`own_thread::takes_mention`), so the summon path takes it.
pub async fn accept_mention(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  message: &Message,
) -> anyhow::Result<Option<String>> {
  let features = &handles.features;
  if !any_listener(features)? {
    return Ok(None);
  }
  let origin = origin_of_message(message)?;
  let thread = gateway_thread_message(message)?;
  let Some(target) = own_thread::resolve_mention(adapter, features, &origin, &thread).await? else {
    return Ok(None);
  };
  let taken = mention::take_mention(adapter, handles, &target, &origin, &thread).await?;
  Ok(Some(taken.map_or(target.session_id, |(session_id, _)| session_id)))
}

/// Connect-time catch-up of every listened place of Feishu: the topic listeners through `backfill`, then each group
/// listener through its message list. Returns the count of places that landed messages.
pub async fn backfill_on_connect(
  handles: &Arc<Handles>,
  client: FeishuClient,
  retry: &mut CatchUpRetry,
) -> anyhow::Result<usize> {
  let features = &handles.features;
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::with_client(
    Bot::new(Arc::clone(handles), api_base_of(&handles.features)),
    client.clone(),
  ));
  let mut places = backfill::thread_places(&adapter, handles)?;
  let shared = Arc::clone(handles);
  places.extend(catch_up_retry::channel_places(
    features,
    &FEISHU,
    catch_up::channel_listeners(features, &FEISHU)?,
    move |key, file| {
      let (client, adapter, handles) = (client.clone(), Arc::clone(&adapter), Arc::clone(&shared));
      Box::pin(async move { catch_up_chat(&client, &adapter, &handles, &key, &file, None).await })
    },
  )?);
  Ok(retry.walk(features, &FEISHU, places).await?)
}

/// The catch-up of one reopened session's listened Feishu places, topics and groups. A session that listens to no
/// Feishu place does nothing. A place whose read fails is logged and the others still catch up. `request_id` is the
/// request the reopen ran under: a mention's names the message that mentioned the bot, which the catch-up then stores as
/// the mention it is.
pub async fn catch_up_session(
  handles: &Arc<Handles>,
  session_id: &str,
  request_id: &str,
) -> anyhow::Result<()> {
  let features = &handles.features;
  let home = arrival::home_of(features)?;
  let places = places_of(&home, &FEISHU, session_id)?;
  if places.is_empty() {
    return Ok(());
  }
  let bot = Bot::new(Arc::clone(handles), api_base_of(&handles.features));
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::new(bot.clone()));
  let mention_id = reopen::mention_request_message(FEISHU.name, request_id);
  for place in places {
    let caught = if place.origin.is_some() {
      backfill::catch_up_reopened_place(&adapter, handles, session_id, &place, mention_id).await
    } else {
      match bot.client() {
        Ok(client) => {
          catch_up_chat(&client, &adapter, handles, &place.key, &place.file, mention_id).await
        }
        Err(error) => Err(error.into()),
      }
    };
    if let Err(error) = caught {
      backfill::log_reopen_failure(&FEISHU, session_id, &place.key, &error);
    }
  }
  Ok(())
}

/// The catch-up of one group listener. The group's messages newer than the window floor are walked newest first, and the
/// ones after their read point land (`accept_arrival` keeps the read points). Each topic a reply in the window belongs to
/// catches up from its own read point, as do the topics the file holds read points for. The window is the last 7 days,
/// widened to the group's read point when that is older. `mention_id` is the id of the message a reopen's mention
/// request names. Returns the count of messages landed.
async fn catch_up_chat(
  client: &FeishuClient,
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  key: &str,
  file: &ListenerFile,
  mention_id: Option<&str>,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  if !catch_up::takes_catch_up(features, &FEISHU, key, file).await? {
    return Ok(0);
  }
  let parts = split_key(key, 2).ok_or_else(|| {
    ThreadReplyError::failure(format!("the Feishu chat listener key {key} names no chat"))
  })?;
  let (tenant_key, chat_id) = (parts[0], parts[1]);
  let window_start = catch_up::window_start(clock::now_millis());
  let floor_millis = catch_up::floor_millis(&FEISHU, file, window_start);
  // The group's messages newest first: the walk stops at the first message older than the floor.
  let mut window: Vec<Value> = Vec::new();
  let mut page_token: Option<String> = None;
  'walk: loop {
    let Page { items, next_page_token } = client
      .chat_messages(chat_id, PAGE_SIZE, page_token.as_deref())
      .await
      .map_err(ThreadReplyError::failure)?;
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
    let root = item
      .get(ROOT_ID)
      .and_then(Value::as_str)
      .filter(|root| !root.is_empty())
      .unwrap_or(message_id);
    let thread_id = item.get(THREAD_ID).and_then(Value::as_str).filter(|id| !id.is_empty());
    if root != message_id {
      topics.insert(root.to_string());
      continue;
    }
    let origin = json!({(TENANT_KEY): tenant_key, (CHAT_ID): chat_id, (ROOT_ID): root, (THREAD_ID): thread_id});
    let thread = adapter::thread_message(item).map_err(ThreadReplyError::failure)?;
    if backfill::accept_arrival(adapter, handles, &origin, &thread, mention_id).await?.is_some() {
      landed += 1;
    }
  }
  let topics_landed = catch_up::catch_up_threads(
    adapter,
    handles,
    key,
    file,
    topics,
    |topic| json!({(TENANT_KEY): tenant_key, (CHAT_ID): chat_id, (ROOT_ID): topic, (THREAD_ID): Value::Null}),
    mention_id,
  )
  .await?;
  Ok(landed + topics_landed)
}

/// A string field of a list item, which a listed message always names.
fn text_of<'a>(item: &'a Value, field: &str) -> Result<&'a str, ThreadReplyError> {
  item
    .get(field)
    .and_then(Value::as_str)
    .ok_or_else(|| ThreadReplyError::failure(format!("a Feishu message has no {field}")))
}

/// The acceptance of the operator's message in their one-to-one chat with the bot. Its `root_id` names the chain it
/// answers; a message that answers nothing starts its own. The chain's listener takes it, and one that reaches no
/// listener takes the shared no-receiver path.
async fn accept_direct(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  message: &Message,
) -> anyhow::Result<Option<String>> {
  let features = &handles.features;
  let origin = json!({
    (TENANT_KEY): message.tenant_key,
    (CHAT_ID): operator_dm::dm_chat_id(&message.chat_id),
    (ROOT_ID): message.root_id.as_deref().unwrap_or(&message.message_id),
    (THREAD_ID): message.thread_id,
  });
  let thread = gateway_thread_message(message)?;
  let Some(target) = arrival::resolve(features, &FEISHU, &origin)? else {
    return Ok(answer_unreceived(adapter, handles, &origin, &thread).await?);
  };
  if shared_dm::takes_reopen(adapter, features, &target, &origin, &thread).await? {
    return Ok(shared_dm::land_reopened(adapter, handles, &target, &origin, &thread).await?);
  }
  Ok(backfill::accept_arrival(adapter, handles, &origin, &thread, None).await?)
}

/// The routing of one parsed event to the shared core. A group message reaches the listened place it names. A person's
/// `@` is taken by a listened place first; otherwise it opens or reattaches the session, once the sender is a person
/// `feishu.allowed_users` lists. Returns the session the event reached, or None when no session took it.
pub async fn route_inbound(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  allowed: &IndexMap<String, String>,
  inbound: Inbound,
) -> anyhow::Result<Option<String>> {
  match inbound {
    Inbound::Drop(_) => Ok(None),
    Inbound::Listened(message) => accept_message(adapter, handles, &message).await,
    Inbound::Direct(message) => {
      // Another person's direct message reaches no session.
      if operator_dm::operator(&handles.features)?.as_deref() != Some(message.sender_id.as_str()) {
        return Ok(None);
      }
      accept_direct(adapter, handles, &message).await
    }
    Inbound::Summon(message) => {
      if let Some(session) = accept_mention(adapter, handles, &message).await? {
        return Ok(Some(session));
      }
      if message.bot || !allowed.contains_key(&message.sender_id) {
        return Ok(None);
      }
      adapter::accept_summon(adapter, handles, &message).await
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_gateway_bot_post_is_marked_by_its_app_and_names_no_person() {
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
    assert_eq!(thread.id, "1700000000000-om_bot");
  }
}
