//! The Feishu side of the shared thread core: the session namespace, the composite message id, the bot handle, and the
//! `FeishuThreadAdapter` the core works through. The core's entries for the reply and the summon paths are wrapped here
//! with the bot's handle.
//!
//! A Feishu message id is `om_…` and carries no order, so the adapter names each message `<create_time ms>-<om_id>`.
//! Only this module builds and splits that composite. The core orders it through `IdOrdering::TimeThenId`.

use std::sync::Arc;

use crate::listener::own_post;
use crate::listener::sender_role::SenderRole;
use crate::summon::{self, FEISHU_NAMESPACE, namespaced_uuid};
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
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::OnceCell;

use crate::platforms::feishu::api_base::api_base_of;
use crate::platforms::feishu::client::{FeishuAPIError, FeishuClient, Page};
use crate::platforms::feishu::config::FeishuConfig;
use crate::platforms::feishu::event::{self, Message};
use crate::platforms::feishu::fields::{
  CHAT_ID, CREATE_TIME, MESSAGE_ID, MESSAGE_TYPE, ROOT_ID, SENDER, SENDER_TYPE, THREAD_ID,
};
use crate::platforms::feishu::metadata::{FEISHU_ORIGIN, FeishuOrigin};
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
}

impl FeishuThreadAdapter {
  pub fn new(bot: Bot) -> Self {
    Self { bot, client: OnceCell::new() }
  }

  /// The adapter over a client the listener already holds.
  pub fn with_client(bot: Bot, client: FeishuClient) -> Self {
    let cell = OnceCell::new();
    assert!(cell.set(client).is_ok(), "the Feishu client is inserted into an empty slot");
    Self { bot, client: cell }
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

  /// A person's name from the contact read; the open id when the read fails or the person has no name. A bot's post
  /// names the bot's app id, since the contact read does not name an app.
  fn sender_label<'a>(
    &'a self,
    message: &'a ThreadMessage,
  ) -> BoxFuture<'a, Result<String, ThreadReplyError>> {
    Box::pin(async move {
      match (message.user.as_deref(), message.bot_id.as_deref()) {
        (Some(open_id), _) => {
          let client = self.client().await.map_err(ThreadReplyError::failure)?;
          match client.user_name(open_id).await {
            Ok(Some(name)) => Ok(name),
            Ok(None) => Ok(open_id.to_string()),
            Err(error) => {
              tracing::warn!(event = "feishu_user_name_unresolved", user = open_id, error = %error);
              Ok(open_id.to_string())
            }
          }
        }
        (None, Some(app_id)) => Ok(app_id.to_string()),
        (None, None) => Err(ThreadReplyError::failure("the Feishu message names no sender")),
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
      let config = self.bot.config()?;
      let owners = &config.section::<FeishuConfig>(NAME).allowed_users;
      let client = self.client().await?;
      if !owners::chat_has_owner(client, owners, chat_id).await? {
        bail!("chat {chat_id} has no listed owner among its members, so the reply is refused");
      }
      let uuid = namespaced_uuid(FEISHU_NAMESPACE, post_key);
      let created = client.reply_in_thread(str_field(address, ROOT_ID)?, text, &uuid).await?;
      let posted =
        created[MESSAGE_ID].as_str().context("the created Feishu message names no message_id")?;
      own_post::record_post(&self.bot.handles.features, &FEISHU, posted, session_id).await?;
      Ok(())
    })
  }

  fn find_own_post_by_key<'a>(
    &'a self,
    address: &'a Value,
    _post_key: &'a str,
    text: &'a str,
    created_after: &'a str,
    messages: Option<&'a [ThreadMessage]>,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      let app_id = self.bot.app_id()?;
      let thread = match messages {
        Some(messages) => messages.to_vec(),
        None => {
          let thread_id = address.get(THREAD_ID).and_then(Value::as_str);
          self.thread_messages(str_field(address, ROOT_ID)?, thread_id).await?
        }
      };
      let created_after = UtcDateTime::parse(created_after)?;
      for message in thread {
        if message.bot_id.as_deref() == Some(app_id.as_str()) && message.text == text {
          let timestamp =
            message.created_at.as_deref().context("a Feishu thread message has no timestamp")?;
          if UtcDateTime::parse(timestamp)? >= created_after {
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
    Box::pin(async move {
      let origin = origin_of(origin)?;
      self.thread_messages(&origin.root_id, origin.thread_id.as_deref()).await
    })
  }

  fn operator_present<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let chat_id = str_field(address, CHAT_ID).map_err(ThreadReplyError::failure)?;
      let config = self.bot.config().map_err(ThreadReplyError::failure)?;
      let owners = &config.section::<FeishuConfig>(NAME).allowed_users;
      let client = self.client().await.map_err(ThreadReplyError::failure)?;
      owners::chat_has_owner(client, owners, chat_id).await.map_err(ThreadReplyError::failure)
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
      let mut messages = self.thread_messages(&origin.root_id, origin.thread_id.as_deref()).await?;
      if let Some(root) = self.root_message(&origin, &messages).await? {
        messages.insert(0, root);
      }
      Ok(messages)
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
  let block = json!({
    (CHAT_ID): message.chat_id,
    (ROOT_ID): message.thread_root()?,
    (MENTION_ID): composite_id(&message.create_time, &message.message_id),
  });
  let label = format!("{SESSION_LABEL}{}", message.chat_id);
  let content = thread_entry::summon_content(&FEISHU, message.text.as_deref());
  let sender = adapter
    .sender_label(&ThreadMessage {
      id: composite_id(&message.create_time, &message.message_id),
      user: Some(message.sender_id.clone()),
      text: String::new(),
      created_at: None,
      metadata: None,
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
mod tests {
  use super::*;
  use crate::platforms::feishu::event::Inbound;
  use crate::platforms::feishu::listener_intake::route_inbound;
  use crate::platforms::feishu::test_support::{Answer, Home, Stub, serve};
  use charliebot_compat::http_client;
  use charliebot_tasks::archive_scanner;
  use charliebot_tasks::session_archive;
  use std::collections::BTreeMap;

  #[test]
  fn a_composite_id_splits_into_its_message_id() {
    let composite = composite_id("1700000000000", "om_abc-1");
    assert_eq!(composite, "1700000000000-om_abc-1");
    assert_eq!(message_id_of(&composite).unwrap(), "om_abc-1");
    assert!(message_id_of("om_100").is_err());
    assert!(message_id_of("abc-om_100").is_err());
  }

  #[test]
  fn composite_ids_order_by_milliseconds_then_message_id() {
    assert!(
      thread_entry::IdOrdering::TimeThenId.key("1700000000000-om_b")
        < thread_entry::IdOrdering::TimeThenId.key("1700000000001-om_a")
    );
    assert!(
      thread_entry::IdOrdering::TimeThenId.key("1700000000000-om_a")
        < thread_entry::IdOrdering::TimeThenId.key("1700000000000-om_b")
    );
  }

  #[test]
  fn only_a_reaction_the_app_added_counts_as_its_ack() {
    let own =
      json!({"reaction_id": "r1", "operator": {"operator_type": "app", "operator_id": "cli_me"}});
    let user = json!({"reaction_id": "r2", "operator": {"operator_type": "user", "operator_id": {"open_id": "ou_1"}}});
    let other_app = json!({"reaction_id": "r3", "operator": {"operator_type": "app", "operator_id": "cli_other"}});
    assert!(is_own_app_reaction(&own, "cli_me"));
    assert!(!is_own_app_reaction(&user, "cli_me"));
    assert!(!is_own_app_reaction(&other_app, "cli_me"));
  }

  #[test]
  fn the_session_id_derives_from_tenant_chat_and_root() {
    let first = summon_session_id("tk_1", "oc_1", "om_root");
    assert_eq!(first, "151036e3-6544-5978-ab8d-267c9c58a5fc");
    assert_eq!(first, summon_session_id("tk_1", "oc_1", "om_root"));
    assert_ne!(first, summon_session_id("tk_1", "oc_1", "om_other"));
    assert_ne!(first, summon_session_id("tk_2", "oc_1", "om_root"));
    assert_ne!(first, summon_session_id("tk_1", "oc_2", "om_root"));
  }

  #[tokio::test]
  async fn a_reply_into_a_chat_with_no_listed_person_is_refused_before_the_post() {
    let members = json!({
      "code": 0,
      "data": {"items": [{"member_id": "ou_synthetic_member", "member_id_type": "open_id"}], "has_more": false},
    });
    let stub = serve(move |_| Answer::json(members.clone())).await;
    let home = Home::new();
    let http =
      http_client::client(&http_client::Settings::from_env()).expect("the HTTP client builds");
    let client =
      FeishuClient::new(http, stub.base_url.clone(), "cli_adapter_post", "synthetic-secret");
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
    let adapter = FeishuThreadAdapter::with_client(bot, client);
    let address = json!({"chat_id": "oc_synthetic_post", "root_id": "om_root"});
    let error = adapter
      .post(&address, "hello", "post-key-1", "synthetic-session")
      .await
      .expect_err("the reply is refused");
    assert!(error.to_string().contains("oc_synthetic_post"), "the error names the chat: {error}");
    let requests = stub.requests.lock().unwrap();
    assert!(
      requests.iter().all(|request| !request.target.contains("/reply")),
      "no reply was posted"
    );
  }

  /// The adapter of the app `app_id`, whose Open API is `stub`.
  fn name_adapter(home: &Home, stub: &Stub, app_id: &str) -> FeishuThreadAdapter {
    let http =
      http_client::client(&http_client::Settings::from_env()).expect("the HTTP client builds");
    let client = FeishuClient::new(http, stub.base_url.clone(), app_id, "synthetic-secret");
    let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
    FeishuThreadAdapter::with_client(bot, client)
  }

  /// A message one person wrote, as the thread reads it: the person's open id, and no bot id.
  fn person_message(open_id: &str) -> ThreadMessage {
    ThreadMessage {
      id: "om_person".to_string(),
      user: Some(open_id.to_string()),
      text: "hello".to_string(),
      created_at: None,
      metadata: None,
      bot_id: None,
      author_name: None,
    }
  }

  #[tokio::test]
  async fn a_feishu_person_is_labeled_by_their_contact_name_read_once() {
    let stub =
      serve(|_| Answer::json(json!({"code": 0, "data": {"user": {"name": "Synthetic Person"}}})))
        .await;
    let home = Home::new();
    let adapter = name_adapter(&home, &stub, "cli_name_once");
    let first = adapter.sender_label(&person_message("ou_synthetic_person")).await.unwrap();
    let second = adapter.sender_label(&person_message("ou_synthetic_person")).await.unwrap();
    assert_eq!((first.as_str(), second.as_str()), ("Synthetic Person", "Synthetic Person"));
    let requests = stub.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "a second label of the same person reads no name again");
    assert!(
      requests[0].target.starts_with("/open-apis/contact/v3/users/ou_synthetic_person"),
      "the name is read by the person's open id: {}",
      requests[0].target
    );
  }

  #[tokio::test]
  async fn a_feishu_person_whose_contact_answer_names_none_is_labeled_by_id() {
    let stub = serve(|_| Answer::json(json!({"code": 0, "data": {"user": {}}}))).await;
    let home = Home::new();
    let adapter = name_adapter(&home, &stub, "cli_name_none");
    let label = adapter.sender_label(&person_message("ou_unnamed_person")).await.unwrap();
    assert_eq!(label, "ou_unnamed_person");
  }

  #[tokio::test]
  async fn a_feishu_person_whose_contact_read_fails_is_labeled_by_id() {
    let stub =
      serve(|_| Answer::json(json!({"code": 99991672, "msg": "no contact read scope"}))).await;
    let home = Home::new();
    let adapter = name_adapter(&home, &stub, "cli_name_failed");
    let label = adapter.sender_label(&person_message("ou_failed_person")).await.unwrap();
    assert_eq!(label, "ou_failed_person", "a failed name read leaves the id as the label");
  }

  #[tokio::test]
  async fn a_feishu_app_post_is_labeled_by_its_app_id_with_no_contact_read() {
    let stub =
      serve(|_| Answer::json(json!({"code": 0, "data": {"user": {"name": "Should Not Be Read"}}})))
        .await;
    let home = Home::new();
    let adapter = name_adapter(&home, &stub, "cli_build_app");
    let app_post = ThreadMessage {
      id: "om_app_post".to_string(),
      user: None,
      text: "bot post".to_string(),
      created_at: None,
      metadata: None,
      bot_id: Some("cli_build_app".to_string()),
      author_name: None,
    };
    assert_eq!(adapter.sender_label(&app_post).await.unwrap(), "cli_build_app");
    assert!(stub.requests.lock().unwrap().is_empty(), "an app post reads no contact name");
  }

  fn thread_item(message_id: &str, create_time: &str, text: &str) -> Value {
    json!({
      "message_id": message_id,
      "create_time": create_time,
      "thread_id": "omt_thread",
      "chat_id": "oc_chat",
      "sender": {"id": "ou_synthetic_member", "sender_type": "user"},
      "msg_type": "text",
      "body": {"content": json!({"text": text}).to_string()},
    })
  }

  fn thread_event(message_id: &str, create_time: &str, text: &str) -> Message {
    Message {
      tenant_key: "tk_synthetic".to_string(),
      chat_id: "oc_chat".to_string(),
      message_id: message_id.to_string(),
      root_id: Some("om_root".to_string()),
      thread_id: Some("omt_thread".to_string()),
      create_time: create_time.to_string(),
      sender_id: "ou_synthetic_member".to_string(),
      bot: false,
      mentions: Vec::new(),
      text: Some(text.to_string()),
    }
  }

  #[tokio::test]
  async fn a_ttl_archived_thread_skips_an_unmentioned_follow_up_and_an_at_reopens_it_with_the_follow_up()
   {
    // The window clock reads a fixed time, so the create times are recent by that clock and not by the wall clock. The
    // backfill window reads a thread by its newest message, and a reopen catches up only inside it. The fixed time
    // sits well after the thread's root, so both replies are newer than the read point the reopen starts from.
    const NOW_MILLIS: i64 = 1_800_000_000_000;
    let _clock = crate::listener::clock::inject_now_millis(NOW_MILLIS);
    let (follow_time, mention_time) =
      ((NOW_MILLIS - 2_000).to_string(), (NOW_MILLIS - 1_000).to_string());
    let history = json!({
      "code": 0,
      "data": {
        "items": [
          thread_item("om_root", "1700000000000", "first question"),
          thread_item("om_follow", &follow_time, "follow-up without a mention"),
          thread_item("om_mention", &mention_time, "please answer"),
        ],
        "has_more": false,
      },
    });
    let stub = serve(move |request| {
      if request.target.contains("/messages") {
        Answer::json(history.clone())
      } else {
        Answer::json(json!({"code": 0, "data": {}}))
      }
    })
    .await;
    let home = Home::with_api(&stub);
    let session_id = summon_session_id("tk_synthetic", "oc_chat", "om_root");
    let origin = json!({
      "tenant_key": "tk_synthetic", "chat_id": "oc_chat", "root_id": "om_root", "thread_id": "omt_thread",
    });
    home.thread_session(&session_id, origin, Some("1700000000000-om_root")).await;
    let ttl_since = UtcDateTime::parse("2020-01-01T00:00:00Z").expect("the fixed timestamp parses");
    session_archive::write_fields(&home.features.store, &session_id, "ttl", Some(ttl_since))
      .await
      .unwrap();
    assert_eq!(archive_scanner::scan_once(&home.handles.tasks).await.unwrap(), 1);
    assert_eq!(home.features.store.task_state(&session_id).unwrap(), "archived");
    let http =
      http_client::client(&http_client::Settings::from_env()).expect("the HTTP client builds");
    let client = FeishuClient::new(http, stub.base_url.clone(), "cli_thread", "synthetic-secret");
    let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::with_client(
      Bot::new(Arc::clone(&home.handles), stub.base_url.clone()),
      client.clone(),
    ));
    let allowed = BTreeMap::new();

    let follow =
      Inbound::Listened(thread_event("om_follow", &follow_time, "follow-up without a mention"));
    assert_eq!(
      route_inbound(&adapter, &home.handles, &client, &allowed, follow).await.unwrap(),
      None
    );
    assert_eq!(home.features.store.task_state(&session_id).unwrap(), "archived");

    let mention = Inbound::Summon(thread_event("om_mention", &mention_time, "please answer"));
    assert_eq!(
      route_inbound(&adapter, &home.handles, &client, &allowed, mention).await.unwrap(),
      Some(session_id.clone())
    );

    assert_eq!(home.features.store.task_state(&session_id).unwrap(), "open");
    let meta = home.features.store.get_session(&session_id).await.unwrap().unwrap();
    assert_eq!(session_archive::mode_of(&meta).unwrap(), session_archive::ArchiveMode::Ttl);
    let stored: String = home
      .features
      .store
      .load_chat_events_sync(&session_id)
      .unwrap()
      .iter()
      .map(|event| event.to_value().to_string())
      .collect();
    assert!(stored.contains("follow-up without a mention"), "{stored}");
  }

  #[test]
  fn any_human_message_in_a_thread_names_its_sender() {
    let item = json!({
      "message_id": "om_human",
      "create_time": "1700000000000",
      "sender": {"id": "ou_synthetic_stranger", "sender_type": "user"},
      "msg_type": "text",
      "body": {"content": "{\"text\":\"hi\"}"},
    });
    let message = thread_message(&item).unwrap();
    assert_eq!(message.user.as_deref(), Some("ou_synthetic_stranger"));
  }

  #[test]
  fn a_deleted_history_item_is_not_a_thread_message() {
    let mut item = thread_item("om_deleted", "1700000000000", "removed");
    item["deleted"] = json!(true);
    assert!(live_thread_message(&item).unwrap().is_none());

    let live =
      live_thread_message(&thread_item("om_live", "1700000000001", "kept")).unwrap().unwrap();
    assert_eq!(live.text, "kept");
  }
}
