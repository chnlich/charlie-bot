//! The Feishu side of the shared thread core: the session namespace, the composite message id, the bot handle, and the
//! `FeishuThreadAdapter` the core works through. The core's entries for the reply and the summon paths are wrapped here
//! with the bot's handle.
//!
//! A Feishu message id is `om_…` and carries no order, so the adapter names each message `<create_time ms>-<om_id>`.
//! Only this module builds and splits that composite. The core orders it through `IdOrdering::TimeThenId`.

use std::sync::{Arc, Mutex};

use crate::listener::own_post;
use crate::listener::sender_role::{BOT_NAME, SenderRole};
use crate::summon::{self, FEISHU_NAMESPACE, namespaced_uuid};
use crate::thread_base::{DmSummon, OperatorDm};
use crate::thread_entry::{
  self, Summon, ThreadAdapter, ThreadMessage, ThreadPlatform, ThreadReplyError,
};
use anyhow::{Context, bail};
use axum::http::StatusCode;
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::MENTION_ID;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::OnceCell;

use crate::platforms::feishu::api_base::api_base_of;
use crate::platforms::feishu::client::{FeishuAPIError, FeishuClient, Page};
use crate::platforms::feishu::config::FeishuConfig;
use crate::platforms::feishu::event::{self, Message};
use crate::platforms::feishu::fields::{
  CHAT_ID, CREATE_TIME, MESSAGE_ID, MESSAGE_TYPE, ROOT_ID, SENDER, SENDER_TYPE, TENANT_KEY,
  THREAD_ID,
};
use crate::platforms::feishu::members::{self, GroupDirectory, LabelContext};
use crate::platforms::feishu::mentions;
use crate::platforms::feishu::metadata::{FEISHU_ORIGIN, FeishuOrigin};
use crate::platforms::feishu::operator_dm;
use crate::platforms::feishu::owners;
use crate::platforms::feishu::package::NAME;
use crate::platforms::feishu::thread_contract::FEISHU;

/// The reaction the bot lights on a summon: Feishu's `OnIt` emoji, which means "received".
pub const ACK_EMOJI: &str = "OnIt";
/// The label prefix of a session created from a Feishu summon. The chat id follows it.
const SESSION_LABEL: &str = "Feishu · ";

/// The deterministic session id of the Feishu thread a summon names (`summon_session_id`). Its key is known before the
/// thread exists, because the summon's own message id stands in for the root until the first reply.
pub fn summon_session_id(tenant_key: &str, chat_id: &str, root_id: &str) -> String {
  summon::summon_session_id(FEISHU_NAMESPACE, &FEISHU, &[tenant_key, chat_id, root_id])
}

/// The composite id of one message: its creation time in milliseconds, a dash, and its `om_` id.
pub fn composite_id(create_time: &str, message_id: &str) -> String {
  format!("{create_time}-{message_id}")
}

/// The `om_` id of a composite id.
pub fn message_id_of(composite: &str) -> anyhow::Result<&str> {
  match composite.split_once('-') {
    Some((millis, message_id)) if is_millis(millis) && !message_id.is_empty() => Ok(message_id),
    _ => bail!("a Feishu message id is <milliseconds>-<message id>, got {composite:?}"),
  }
}

/// Whether a composite id's millisecond part is digits only (`is_millis`).
pub fn is_millis(text: &str) -> bool {
  !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The RFC 3339 time of a millisecond string, as the core's timestamp compare reads it.
pub(crate) fn rfc3339_of_millis(millis: &str) -> anyhow::Result<String> {
  let millis: i128 =
    millis.parse().with_context(|| format!("create_time is not milliseconds: {millis:?}"))?;
  let time = OffsetDateTime::from_unix_timestamp_nanos(millis * 1_000_000)
    .with_context(|| format!("create_time is out of range: {millis}"))?;
  Ok(time.format(&Rfc3339)?)
}

/// The bot's handle on Feishu: the feature context that reads the config and the credentials on each call, and the
/// Open API base URL (`BASE_URL` in production).
#[derive(Clone)]
pub struct Bot {
  pub(crate) handles: Arc<Handles>,
  base_url: String,
}

impl Bot {
  pub fn new(handles: Arc<Handles>, base_url: impl Into<String>) -> Self {
    Self { handles, base_url: base_url.into() }
  }

  /// The app's client, built on `credentials.feishu.app_id` and `app_secret`. A missing value fails the call.
  pub fn client(&self) -> anyhow::Result<FeishuClient> {
    client_from(&self.handles.features, &self.base_url)
  }

  /// The app id, which is the sender id of every message the bot posts.
  pub fn app_id(&self) -> anyhow::Result<String> {
    Ok(self.handles.features.credentials.get()?.require(NAME, "app_id")?)
  }

  /// The loaded config, read for one call.
  pub(crate) fn config(&self) -> anyhow::Result<Arc<CharlieBotConfig>> {
    Ok(self.handles.features.config.get()?)
  }

  /// The group directory of `chat_id` for one `feishu read`: the members and the bot's identity, each read
  /// best-effort so a minimal answer still serves the read.
  pub(crate) async fn read_directory<'a>(
    &self,
    client: &FeishuClient,
    chat_id: &str,
    allowed: &'a IndexMap<String, String>,
  ) -> Result<GroupDirectory<'a>, ThreadReplyError> {
    let app_id = self.app_id().map_err(ThreadReplyError::failure)?;
    Ok(members::directory(client, chat_id, allowed, app_id).await)
  }
}

/// The app's client for `base_url`, built on `credentials.feishu.app_id` and `app_secret`. A missing value fails the call.
pub fn client_from(features: &FeatureContext, base_url: &str) -> anyhow::Result<FeishuClient> {
  let credentials = features.credentials.get()?;
  let app_id = credentials.require(NAME, "app_id")?;
  let app_secret = credentials.require(NAME, "app_secret")?;
  let http = http_client::client(&Settings::from_env())?;
  Ok(FeishuClient::new(http, base_url.to_string(), app_id, app_secret))
}

/// The Feishu thread's `ThreadAdapter` (`FeishuThreadAdapter`). The client is built on the first platform call and reused.
pub struct FeishuThreadAdapter {
  bot: Bot,
  client: OnceCell<FeishuClient>,
  // The post key of the direct-message root this adapter sent: that post is already in the chain.
  opened_root: Mutex<Option<String>>,
}

impl FeishuThreadAdapter {
  pub fn new(bot: Bot) -> Self {
    Self { bot, client: OnceCell::new(), opened_root: Mutex::new(None) }
  }

  /// The adapter over a client the listener already holds.
  pub fn with_client(bot: Bot, client: FeishuClient) -> Self {
    let cell = OnceCell::new();
    assert!(cell.set(client).is_ok(), "the Feishu client is inserted into an empty slot");
    Self { bot, client: cell, opened_root: Mutex::new(None) }
  }

  /// The client every platform call posts through, built once.
  pub async fn client(&self) -> anyhow::Result<&FeishuClient> {
    self.client.get_or_try_init(|| async { self.bot.client() }).await
  }

  /// Every live message of a thread, oldest first. The thread id comes from the origin when it holds one, else from the
  /// root message, which names its thread once the first reply has created it. A thread that does not exist yet has no
  /// messages.
  pub(crate) async fn thread_messages(
    &self,
    root_id: &str,
    thread_id: Option<&str>,
  ) -> anyhow::Result<Vec<ThreadMessage>> {
    let client = self.client().await?;
    let thread_id = match thread_id {
      Some(thread_id) => thread_id.to_string(),
      None => match client.message(root_id).await?.get(THREAD_ID).and_then(Value::as_str) {
        Some(thread_id) => thread_id.to_string(),
        None => return Ok(Vec::new()),
      },
    };
    let mut messages = Vec::new();
    let mut page_token = None;
    loop {
      let Page { items, next_page_token } =
        client.thread_messages(&thread_id, page_token.as_deref()).await?;
      for item in &items {
        if let Some(message) = live_thread_message(item)? {
          messages.push(message);
        }
      }
      match next_page_token {
        Some(token) => page_token = Some(token),
        None => return Ok(messages),
      }
    }
  }

  /// The summon's root message, when the thread listing does not already carry it. The root holds the summon's text in a
  /// thread the bot started from a message, and a deleted root is absent from the reply read.
  pub(crate) async fn root_message(
    &self,
    origin: &FeishuOrigin,
    thread_messages: &[ThreadMessage],
  ) -> anyhow::Result<Option<ThreadMessage>> {
    if thread_messages
      .iter()
      .any(|message| message_id_of(&message.id).ok() == Some(origin.root_id.as_str()))
    {
      return Ok(None);
    }
    let item = self.client().await?.message(&origin.root_id).await?;
    live_thread_message(&item)
  }

  /// The live messages of the place `origin` names: its topic, or in the operator's direct-message chat its reply
  /// chain.
  pub(crate) async fn conversation(
    &self,
    origin: &FeishuOrigin,
  ) -> anyhow::Result<Vec<ThreadMessage>> {
    if operator_dm::is_dm_chat_id(&origin.chat_id) {
      return self.chain(&origin.chat_id, &origin.root_id).await;
    }
    self.thread_messages(&origin.root_id, origin.thread_id.as_deref()).await
  }

  async fn chain(&self, chat_id: &str, root_id: &str) -> anyhow::Result<Vec<ThreadMessage>> {
    let client = self.client().await?;
    let items =
      operator_dm::chain_items(client, operator_dm::api_chat_id(chat_id), root_id).await?;
    let mut messages = Vec::new();
    for item in &items {
      if let Some(message) = live_thread_message(item)? {
        messages.push(message);
      }
    }
    Ok(messages)
  }

  /// The post into the operator's direct-message place: a plain reply to the newest message a person wrote in the
  /// chain, or to its root when none has.
  async fn post_in_dm(
    &self,
    chat_id: &str,
    root_id: &str,
    text: &str,
    post_key: &str,
    session_id: &str,
  ) -> anyhow::Result<()> {
    if !self.is_dm_of_operator(chat_id).await? {
      bail!("chat {chat_id} is not the operator's direct-message chat, so the reply is refused");
    }
    let chain = self.chain(chat_id, root_id).await?;
    let answered = match chain.iter().rev().find(|message| message.bot_id.is_none()) {
      Some(message) => message_id_of(&message.id)?,
      None => root_id,
    };
    let uuid = namespaced_uuid(FEISHU_NAMESPACE, post_key);
    let created = self.client().await?.reply(answered, text, &uuid).await?;
    let posted =
      created[MESSAGE_ID].as_str().context("the created Feishu message names no message_id")?;
    own_post::record_post(&self.bot.handles.features, &FEISHU, posted, session_id).await?;
    Ok(())
  }

  async fn is_dm_of_operator(&self, chat_id: &str) -> anyhow::Result<bool> {
    if !operator_dm::is_dm_chat_id(chat_id) {
      return Ok(false);
    }
    let Some(operator) = operator_dm::operator(&self.bot.handles.features)? else {
      return Ok(false);
    };
    let client = self.client().await?;
    operator_dm::is_operators_chat(client, operator_dm::api_chat_id(chat_id), &operator).await
  }

  /// The label context of `messages`: the member directory of the chat their metadata names and the bot's name when a
  /// message is the bot's own post. Neither is fetched when no message can use it.
  async fn labels_for(&self, messages: &[ThreadMessage]) -> Result<LabelContext, ThreadReplyError> {
    let config = self.bot.config().map_err(ThreadReplyError::failure)?;
    let allowed = config.section::<FeishuConfig>(NAME).allowed_users.clone();
    let app_id = self.bot.app_id().map_err(ThreadReplyError::failure)?;
    if members::chat_id_of(messages).is_none() && !members::wants_bot_name(messages, &app_id) {
      return Ok(LabelContext { members: None, allowed, app_id, bot_name: None });
    }
    let client = self.client().await.map_err(ThreadReplyError::failure)?;
    Ok(LabelContext::fetch(client, messages, allowed, app_id).await)
  }
}

/// Whether a reaction in a message's reaction list is one this app added: its operator is the app itself.
fn is_own_app_reaction(item: &Value, app_id: &str) -> bool {
  let operator = item.get("operator");
  let operator_type =
    operator.and_then(|operator| operator.get("operator_type")).and_then(Value::as_str);
  let operator_id =
    operator.and_then(|operator| operator.get("operator_id")).and_then(Value::as_str);
  operator_type == Some("app") && operator_id == Some(app_id)
}

/// One thread message from the message list: the composite id, the sender, and the text. The bot's own posts carry the
/// app id as `bot_id`.
pub fn thread_message(item: &Value) -> anyhow::Result<ThreadMessage> {
  let text_of = |object: &Value, name: &str| -> anyhow::Result<String> {
    Ok(
      object
        .get(name)
        .and_then(Value::as_str)
        .with_context(|| format!("a message has no {name}"))?
        .to_string(),
    )
  };
  let message_id = text_of(item, MESSAGE_ID)?;
  let create_time = text_of(item, CREATE_TIME)?;
  let sender = item.get(SENDER).context("a message has no sender")?;
  let sender_type = text_of(sender, SENDER_TYPE)?;
  let sender_id = text_of(sender, "id")?;
  let thread_id = item
    .get(THREAD_ID)
    .filter(|value| !value.is_null())
    .map(|value| value.as_str().context("a message thread_id is not a string"))
    .transpose()?;
  let deleted = item.get("deleted").and_then(Value::as_bool).unwrap_or(false);
  let text = if deleted {
    String::new()
  } else {
    let message_type = message_type_of(item)?;
    let content = item.get("body").and_then(|body| body.get("content")).and_then(Value::as_str);
    let content = content.with_context(|| format!("message {message_id} has no body content"))?;
    event::render_text(message_type, content, &event::mentions_of(item)?)?
  };
  let is_user = sender_type == "user";
  Ok(ThreadMessage {
    author_name: None,
    id: composite_id(&create_time, &message_id),
    user: is_user.then(|| sender_id.clone()),
    text,
    created_at: Some(rfc3339_of_millis(&create_time)?),
    metadata: Some(json!({
      (MESSAGE_ID): message_id,
      (MESSAGE_TYPE): message_type_of(item)?,
      (CHAT_ID): item.get(CHAT_ID).and_then(Value::as_str),
      (THREAD_ID): thread_id,
    })),
    bot_id: (sender_type == "app").then_some(sender_id.clone()),
  })
}

/// A live Feishu history item as a thread message. Deletion tombstones are no longer messages the listener can take.
fn live_thread_message(item: &Value) -> anyhow::Result<Option<ThreadMessage>> {
  if item.get("deleted").and_then(Value::as_bool).unwrap_or(false) {
    return Ok(None);
  }
  Ok(Some(thread_message(item)?))
}

impl ThreadAdapter for FeishuThreadAdapter {
  fn platform(&self) -> &ThreadPlatform {
    &FEISHU
  }

  /// The session that posted `message`, by the post record its reply wrote under the message's id (`listener::own_post`).
  /// Feishu's posts carry no mark of their own that the message list or the event returns.
  fn own_post_session(&self, message: &ThreadMessage) -> Result<Option<String>, ThreadReplyError> {
    let message_id = message_id_of(&message.id).map_err(ThreadReplyError::failure)?;
    own_post::posted_session(&self.bot.handles.features, &FEISHU, message_id)
  }

  /// A person's name from the group's member list, the operator alias, or the open id; the bot's name on its own
  /// posts, the app id on another app's. The directory and the bot's name resolve once however many messages a batch
  /// holds.
  fn sender_label<'a>(
    &'a self,
    message: &'a ThreadMessage,
  ) -> BoxFuture<'a, Result<String, ThreadReplyError>> {
    Box::pin(async move {
      let labels = self.labels_for(std::slice::from_ref(message)).await?;
      labels
        .label(message)
        .ok_or_else(|| ThreadReplyError::failure("the Feishu message names no sender"))
    })
  }

  /// The backlog's sender labels, resolved through the same directory `sender_label` uses, once for the whole
  /// backlog.
  fn backlog_labels<'a>(
    &'a self,
    messages: &'a [ThreadMessage],
  ) -> BoxFuture<'a, Result<Vec<String>, ThreadReplyError>> {
    Box::pin(async move {
      let labels = self.labels_for(messages).await?;
      Ok(
        messages
          .iter()
          .map(|message| labels.label(message).unwrap_or_else(|| "unknown".to_string()))
          .collect(),
      )
    })
  }

  /// The bot's own Feishu name, when the app names one. A failed read answers None, so a label falls back to the id.
  fn bot_name<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>, ThreadReplyError>> {
    Box::pin(async move {
      let client = self.client().await.map_err(ThreadReplyError::failure)?;
      match client.bot_info().await {
        Ok(info) if !info.app_name.is_empty() => Ok(Some(info.app_name)),
        Ok(_) => Ok(None),
        Err(error) => {
          tracing::warn!(event = "feishu_bot_name_unresolved", error = %error);
          Ok(None)
        }
      }
    })
  }

  fn post<'a>(
    &'a self,
    address: &'a Value,
    text: &'a str,
    post_key: &'a str,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let chat_id = str_field(address, CHAT_ID)?;
      if operator_dm::is_dm_chat_id(chat_id) {
        let root_id = str_field(address, ROOT_ID)?;
        return self.post_in_dm(chat_id, root_id, text, post_key, session_id).await;
      }
      let config = self.bot.config()?;
      let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
      let client = self.client().await?;
      let members = members::chat_members_all(client, chat_id).await?;
      if !owners::has_operator(&members, allowed) {
        bail!("chat {chat_id} has no operator among its members, so the reply is refused");
      }
      let text = mentions::rewrite(text, &members, allowed);
      let uuid = namespaced_uuid(FEISHU_NAMESPACE, post_key);
      let created = client.reply_in_thread(str_field(address, ROOT_ID)?, &text, &uuid).await?;
      let posted =
        created[MESSAGE_ID].as_str().context("the created Feishu message names no message_id")?;
      own_post::record_post(&self.bot.handles.features, &FEISHU, posted, session_id).await?;
      Ok(())
    })
  }

  fn find_own_post_by_key<'a>(
    &'a self,
    address: &'a Value,
    post_key: &'a str,
    text: &'a str,
    created_after: &'a str,
    messages: Option<&'a [ThreadMessage]>,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      if self.opened_root.lock().expect("the root slot is never poisoned").as_deref()
        == Some(post_key)
      {
        return Ok(true);
      }
      let app_id = self.bot.app_id()?;
      let thread = match messages {
        Some(messages) => messages.to_vec(),
        None => {
          let (chat_id, root_id) = (str_field(address, CHAT_ID)?, str_field(address, ROOT_ID)?);
          if operator_dm::is_dm_chat_id(chat_id) {
            self.chain(chat_id, root_id).await?
          } else {
            let thread_id = address.get(THREAD_ID).and_then(Value::as_str);
            self.thread_messages(root_id, thread_id).await?
          }
        }
      };
      // An empty bound searches the whole read.
      let created_after =
        (!created_after.is_empty()).then(|| UtcDateTime::parse(created_after)).transpose()?;
      for message in thread {
        if message.bot_id.as_deref() == Some(app_id.as_str()) && message.text == text {
          let timestamp =
            message.created_at.as_deref().context("a Feishu thread message has no timestamp")?;
          let timestamp = UtcDateTime::parse(timestamp)?;
          if created_after.as_ref().is_none_or(|bound| &timestamp >= bound) {
            return Ok(true);
          }
        }
      }
      Ok(false)
    })
  }

  fn add_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let message_id = message_id_of(str_field(block, FEISHU.mention_key)?)?;
      self.client().await?.add_reaction(message_id, ACK_EMOJI).await?;
      Ok(())
    })
  }

  /// The deletion of the reactions this app added to the summon. Feishu deletes a reaction by its `reaction_id`, which
  /// the list call returns. So the bot finds its own `OnIt` among the message's reactions (operator type `app`,
  /// operator id the app id) and deletes each one.
  fn remove_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let message_id = message_id_of(str_field(block, FEISHU.mention_key)?)?;
      let app_id = self.bot.app_id()?;
      let client = self.client().await?;
      let mut page_token = None;
      loop {
        let Page { items, next_page_token } =
          client.reactions(message_id, ACK_EMOJI, page_token.as_deref()).await?;
        let own_reactions = items.iter().filter(|item| is_own_app_reaction(item, &app_id));
        for item in own_reactions {
          client.delete_reaction(message_id, str_field(item, "reaction_id")?).await?;
        }
        match next_page_token {
          Some(token) => page_token = Some(token),
          None => return Ok(()),
        }
      }
    })
  }

  fn read_thread<'a>(
    &'a self,
    origin: &'a Value,
    _config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, anyhow::Result<Vec<ThreadMessage>>> {
    Box::pin(async move { self.conversation(&origin_of(origin)?).await })
  }

  fn operator_present<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let chat_id = str_field(address, CHAT_ID).map_err(ThreadReplyError::failure)?;
      let config = self.bot.config().map_err(ThreadReplyError::failure)?;
      let allowed = &config.section::<FeishuConfig>(NAME).allowed_users;
      let client = self.client().await.map_err(ThreadReplyError::failure)?;
      let members =
        members::chat_members_all(client, chat_id).await.map_err(ThreadReplyError::failure)?;
      Ok(owners::has_operator(&members, allowed))
    })
  }

  /// The thread's listing with the summon's root in front when the listing lacks it. A top-level summon has no thread
  /// until the bot's first reply, so its reply's answered message is the root, which only the root read holds.
  fn read_for_reply<'a>(
    &'a self,
    origin: &'a Value,
    _config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, anyhow::Result<Vec<ThreadMessage>>> {
    Box::pin(async move {
      let origin = origin_of(origin)?;
      let mut messages = self.conversation(&origin).await?;
      if let Some(root) = self.root_message(&origin, &messages).await? {
        messages.insert(0, root);
      }
      Ok(messages)
    })
  }

  /// Sends `text` to the operator as a new message of their one-to-one chat with the bot.
  fn open_operator_dm<'a>(
    &'a self,
    text: &'a str,
    post_key: &'a str,
    session_id: &'a str,
  ) -> BoxFuture<'a, Result<Option<OperatorDm>, ThreadReplyError>> {
    Box::pin(async move {
      let features = &self.bot.handles.features;
      let Some(operator) = operator_dm::operator(features).map_err(ThreadReplyError::failure)?
      else {
        return Err(ThreadReplyError::refused(
          StatusCode::CONFLICT,
          "feishu.allowed_users names no operator to direct-message",
        ));
      };
      let client = self.client().await.map_err(ThreadReplyError::failure)?;
      let uuid = namespaced_uuid(FEISHU_NAMESPACE, post_key);
      let created = client.send_to_user(&operator, text, &uuid).await.map_err(api_failure)?;
      // The message exists from here on, so every failure names it: a blind retry would post a second one.
      let message_id = created[MESSAGE_ID].as_str().ok_or_else(|| {
        posted_failure(format!(
          "the Feishu direct message is posted, but its answer names no {MESSAGE_ID}"
        ))
      })?;
      let field = |value: &Value, name: &str| {
        value.as_str().map(str::to_string).ok_or_else(|| {
          posted_failure(format!(
            "the Feishu direct message is posted as {message_id}, but its answer names no {name}"
          ))
        })
      };
      let create_time = field(&created[CREATE_TIME], CREATE_TIME)?;
      let chat_id = field(&created[CHAT_ID], CHAT_ID)?;
      let tenant_key = field(&created[SENDER][TENANT_KEY], TENANT_KEY)?;
      own_post::record_post(features, &FEISHU, message_id, session_id).await.map_err(|_| {
        posted_failure(format!(
          "the Feishu direct message is posted as {message_id}, but its post record failed"
        ))
      })?;
      *self.opened_root.lock().expect("the root slot is never poisoned") =
        Some(post_key.to_string());
      Ok(Some(OperatorDm {
        origin: json!({
          (TENANT_KEY): tenant_key,
          (CHAT_ID): operator_dm::dm_chat_id(&chat_id),
          (ROOT_ID): message_id,
        }),
        root_id: composite_id(&create_time, message_id),
      }))
    })
  }

  fn dm_summon<'a>(
    &'a self,
    origin: &'a Value,
    message_id: &'a str,
  ) -> BoxFuture<'a, Result<DmSummon, ThreadReplyError>> {
    Box::pin(async move {
      let origin = origin_of(origin).map_err(ThreadReplyError::failure)?;
      let mut block = json!({
        (CHAT_ID): origin.chat_id,
        (ROOT_ID): origin.root_id,
        (MENTION_ID): message_id,
      });
      if let Some(name) = self.bot_name().await? {
        block[BOT_NAME] = json!(name);
      }
      let session_id = summon_session_id(&origin.tenant_key, &origin.chat_id, &origin.root_id);
      Ok(DmSummon { session_id, block })
    })
  }

  fn is_operator_dm<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let chat_id = str_field(address, CHAT_ID).map_err(ThreadReplyError::failure)?;
      self.is_dm_of_operator(chat_id).await.map_err(api_failure)
    })
  }

  fn address_of(&self, origin: &Value) -> Value {
    let origin = origin_of(origin).expect("a stored feishu_origin names its chat and root");
    let mut address = Map::new();
    address.insert(CHAT_ID.to_string(), json!(origin.chat_id));
    address.insert(ROOT_ID.to_string(), json!(origin.root_id));
    if let Some(thread_id) = origin.thread_id {
      address.insert(THREAD_ID.to_string(), json!(thread_id));
    }
    Value::Object(address)
  }

  fn log_fields(&self, address: &Value) -> Value {
    let thread =
      address.get(THREAD_ID).filter(|value| !value.is_null()).unwrap_or(&address[ROOT_ID]);
    json!({"chat": address[CHAT_ID], "thread": thread})
  }
}

/// The session's origin as the adapter reads it. The slot validator has checked its fields on every write.
fn origin_of(origin: &Value) -> anyhow::Result<FeishuOrigin> {
  serde_json::from_value(origin.clone()).context("feishu_origin is not a Feishu origin")
}

/// A string field of a stored block or address.
fn str_field<'a>(object: &'a Value, name: &str) -> anyhow::Result<&'a str> {
  object
    .get(name)
    .and_then(Value::as_str)
    .with_context(|| format!("the Feishu block names no {name}"))
}

/// The message type a list item carries (`msg_type`).
fn message_type_of(item: &Value) -> anyhow::Result<&str> {
  item.get("msg_type").and_then(Value::as_str).context("a message has no msg_type")
}

impl Bot {
  /// The adapter the wrappers hand the shared core.
  pub(crate) fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    Arc::new(FeishuThreadAdapter::new(self.clone()))
  }

  /// The `post_reply` entry point: it posts `text` into the session's Feishu thread and returns the readback the CLI
  /// prints.
  pub async fn post_reply_with_caller_context(
    &self,
    session_id: &str,
    text: &str,
    thread: Option<&str>,
    request_id: Option<&str>,
    run_started_at: Option<&str>,
    agent_session: Option<&str>,
  ) -> Result<Value, ThreadReplyError> {
    let readback = thread_entry::post_reply_to_thread(
      &self.adapter(),
      &self.handles,
      session_id,
      text,
      thread,
      request_id,
      run_started_at,
      &[],
      agent_session,
    )
    .await?;
    self.record_thread_id(session_id, thread).await?;
    Ok(readback)
  }

  /// The recording of the thread id on the session's origin once the thread exists. The first reply creates the thread,
  /// and the origin carries no thread id until then. A reply to a different listener thread leaves the stored origin
  /// as it is.
  async fn record_thread_id(
    &self,
    session_id: &str,
    reply_thread: Option<&str>,
  ) -> Result<(), ThreadReplyError> {
    let session = self.handles.features.store.get_session(session_id).await?.ok_or_else(|| {
      ThreadReplyError::failure(format!("session {session_id} vanished during the reply"))
    })?;
    let Some(value) = session.extra(FEISHU_ORIGIN).filter(|value| !value.is_null()) else {
      return Ok(());
    };
    let origin = origin_of(value)?;
    // A direct-message chain has no topic: its replies are plain replies.
    if operator_dm::is_dm_chat_id(&origin.chat_id) {
      return Ok(());
    }
    if origin.thread_id.is_some() || reply_thread.is_some_and(|thread| origin.root_id != thread) {
      return Ok(());
    }
    let root = self.client()?.message(&origin.root_id).await.map_err(api_failure)?;
    let thread_id = root.get(THREAD_ID).and_then(Value::as_str).with_context(|| {
      format!("the root message {} has no thread after the reply", origin.root_id)
    })?;
    let origin = FeishuOrigin { thread_id: Some(thread_id.to_string()), ..origin };
    let value = serde_json::to_value(&origin).map_err(ThreadReplyError::failure)?;
    self
      .handles
      .features
      .store
      .update_slot_fields_at(
        session_id,
        FEISHU.name,
        Map::from_iter([(FEISHU_ORIGIN.to_string(), value)]),
        UtcDateTime::now(),
      )
      .await?
      .ok_or_else(|| {
        ThreadReplyError::failure(format!("session {session_id} vanished during the reply"))
      })?;
    Ok(())
  }
}

/// A failure after a direct message is posted: a 500 whose text reaches the caller, unlike `ThreadReplyError::failure`.
fn posted_failure(detail: String) -> ThreadReplyError {
  tracing::error!(error = %detail, "thread_entry_failed");
  ThreadReplyError::refused(StatusCode::INTERNAL_SERVER_ERROR, detail)
}

/// A failed Feishu call as a refusal: 502 with Feishu's message, or the unhandled failure for any other error.
pub fn api_failure(error: anyhow::Error) -> ThreadReplyError {
  match error.downcast::<FeishuAPIError>() {
    Ok(api) => ThreadReplyError::refused(StatusCode::BAD_GATEWAY, api.to_string()),
    Err(other) => ThreadReplyError::failure(other),
  }
}

/// The report of queued Feishu summons lost across a restart (`backfill_lost_summons`).
pub async fn backfill_lost_summons(handles: &Arc<Handles>) -> anyhow::Result<usize> {
  let _features = &handles.features;
  let bot = Bot::new(Arc::clone(handles), api_base_of(&handles.features));
  Ok(thread_entry::backfill_lost_summons(&bot.adapter(), handles).await?)
}

/// The summon's arguments, built from a parsed message and dispatched to the shared core (`accept_summon`).
pub async fn accept_summon(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  message: &Message,
) -> anyhow::Result<Option<String>> {
  let features = &handles.features;
  let session_id = summon_session_id(&message.tenant_key, &message.chat_id, message.thread_root()?);
  let origin = FeishuOrigin {
    tenant_key: message.tenant_key.clone(),
    chat_id: message.chat_id.clone(),
    root_id: message.thread_root()?.to_string(),
    thread_id: message.thread_id.clone(),
  };
  let origin = serde_json::to_value(&origin)?;
  let mut block = json!({
    (CHAT_ID): message.chat_id,
    (ROOT_ID): message.thread_root()?,
    (MENTION_ID): composite_id(&message.create_time, &message.message_id),
  });
  if let Some(name) = adapter.bot_name().await? {
    block[BOT_NAME] = json!(name);
  }
  let label = format!("{SESSION_LABEL}{}", message.chat_id);
  let content = thread_entry::summon_content(&FEISHU, message.text.as_deref());
  let sender = adapter
    .sender_label(&ThreadMessage {
      id: composite_id(&message.create_time, &message.message_id),
      user: Some(message.sender_id.clone()),
      text: String::new(),
      created_at: None,
      metadata: Some(json!({(CHAT_ID): message.chat_id})),
      bot_id: None,
      author_name: None,
    })
    .await?;
  let accepted = thread_entry::accept_summon(
    adapter,
    handles,
    Summon {
      session_id: &session_id,
      label: &label,
      origin: &origin,
      block: &block,
      content: &content,
      user: Some(message.sender_id.as_str()),
      sender: &sender,
      role: SenderRole::of(false, owners::is_operator(features, &message.sender_id)?),
    },
  )
  .await?;
  Ok(Some(accepted))
}

#[cfg(test)]
#[path = "adapter_tests.rs"]
mod tests;
