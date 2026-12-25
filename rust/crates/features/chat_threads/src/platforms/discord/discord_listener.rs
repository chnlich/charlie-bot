//! The Discord side of the shared thread entrypoint: the gateway listener,
//! summon handler, `DISCORD` platform and `DiscordThreadAdapter` the shared thread core works through.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::listener::catch_up_retry::CatchUpRetry;
use crate::listener::own_post;
use crate::listener::sender_role::SenderRole;
use crate::listener_connection::{Backoff, INITIAL_BACKOFF, socket_options};
use crate::summon::{self, DISCORD_NAMESPACE};
use crate::thread_base::{DmSummon, OperatorDm};
use crate::thread_entry::{
  self, Summon, ThreadAdapter, ThreadMessage, ThreadPlatform, ThreadReplyError,
};
use anyhow::Context;
use charliebot_compat::http_client;
use charliebot_compat::ws_client::{self, CloseFrame, Message as WsMessage, Receiver, Sender};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::MENTION_ID;
use charliebot_core::str_methods;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tokio::time::Instant;

use crate::platforms::discord::api_base::api_base_of;
use crate::platforms::discord::config::{DiscordConfig, NAME};
use crate::platforms::discord::discord_client::{
  DiscordClient, Message, User, is_not_found, nonce_of,
};
use crate::platforms::discord::listener_intake::{self, thread_message};
use crate::platforms::discord::metadata::DiscordOrigin;
use crate::platforms::discord::operator_dm;
use crate::platforms::discord::origin_keys::{CHANNEL_ID, GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID};
use crate::platforms::discord::post_lookup;
use crate::platforms::discord::presence;
pub use crate::platforms::discord::thread_contract::{
  DISCORD, FOLLOW_TRIGGER_PREFIX, MAX_POST_CHARS, READ_COMMAND, REPLY_COMMAND,
};

/// The 👀 reaction: the summon ack, lit at the summon and cleared when the question closes.
const ACK_EMOJI: &str = "👀";
const INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);
const DM_NOTICE: &str = "Mention me in a server channel.";
const THREAD_NAME_CHARS: usize = 80;
const STOP_CLOSE_CODES: &[(u16, &str)] = &[
  (4004, "authentication failed"),
  (4010, "invalid shard"),
  (4011, "sharding required"),
  (4012, "invalid API version"),
  (4013, "invalid intents"),
  (4014, "disallowed intents: enable the Message Content intent in the Discord developer portal"),
];
static MENTION_TOKEN_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"<@[!&]?\d+>").expect("the Discord mention pattern is valid"));

/// The deterministic session id of the Discord thread `thread_id` in `guild_id` (`summon_session_id`).
pub fn summon_session_id(guild_id: &str, thread_id: &str) -> String {
  summon::summon_session_id(DISCORD_NAMESPACE, &DISCORD, &[guild_id, thread_id])
}

/// The client that posts to `base_url` through `credentials.discord.bot_token`. A missing token fails the call.
pub fn client_of(features: &FeatureContext, base_url: &str) -> anyhow::Result<DiscordClient> {
  let credentials = features.credentials.get()?;
  let token = crate::platforms::discord::config::require_bot_token(&credentials)?;
  Ok(DiscordClient::new(
    http_client::client(&http_client::Settings::from_env())?,
    base_url.to_string(),
    token,
  ))
}

/// The adapter the listener's intake hands the shared core, reading through `client`.
pub(crate) fn listener_adapter(
  handles: &Arc<Handles>,
  client: DiscordClient,
) -> Arc<dyn ThreadAdapter> {
  let _features = &handles.features;
  Arc::new(DiscordThreadAdapter::with_client(
    Bot::new(Arc::clone(handles), api_base_of(&handles.features)),
    client,
  ))
}

/// The bot's handle on Discord: the feature context that reads the config and the credentials on each call, and the
/// REST base URL (`BASE_URL` in production).
#[derive(Clone)]
pub struct Bot {
  pub(crate) handles: Arc<Handles>,
  base_url: String,
}

impl Bot {
  pub fn new(handles: Arc<Handles>, base_url: impl Into<String>) -> Self {
    Self { handles, base_url: base_url.into() }
  }

  /// The client every outbound call posts through, built on `credentials.discord.bot_token`. A missing
  /// token fails the call.
  pub fn client(&self) -> anyhow::Result<DiscordClient> {
    client_of(&self.handles.features, &self.base_url)
  }

  /// The loaded config, read for one call.
  pub(crate) fn config(&self) -> anyhow::Result<Arc<CharlieBotConfig>> {
    Ok(self.handles.features.config.get()?)
  }

  /// The adapter the wrappers hand the shared core.
  pub(crate) fn adapter(&self) -> Arc<dyn ThreadAdapter> {
    Arc::new(DiscordThreadAdapter::new(self.clone()))
  }

  /// The readback the CLI prints from posting `text` to the session's Discord thread (`post_reply`).
  pub async fn post_reply(&self, session_id: &str, text: &str) -> Result<Value, ThreadReplyError> {
    self.post_reply_with_caller_context(session_id, text, None, None, None, None).await
  }

  /// A reply posted bound to the verified caller's run request.
  pub async fn post_reply_with_caller_context(
    &self,
    session_id: &str,
    text: &str,
    thread: Option<&str>,
    request_id: Option<&str>,
    run_started_at: Option<&str>,
    agent_session: Option<&str>,
  ) -> Result<Value, ThreadReplyError> {
    thread_entry::post_reply_to_thread(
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
    .await
  }
}

/// The Discord thread's `ThreadAdapter` (`DiscordThreadAdapter`). The client is built on the first platform call and
/// reused. A refusal that never reaches Discord (a 404 or a 409 from the session check) needs no token.
pub struct DiscordThreadAdapter {
  bot: Bot,
  client: OnceCell<DiscordClient>,
  bot_user_id: OnceCell<String>,
}

impl DiscordThreadAdapter {
  pub fn new(bot: Bot) -> Self {
    Self { bot, client: OnceCell::new(), bot_user_id: OnceCell::new() }
  }

  pub(crate) fn with_client(bot: Bot, client: DiscordClient) -> Self {
    let cell = OnceCell::new();
    assert!(cell.set(client).is_ok(), "the Discord REST client is inserted into an empty slot");
    Self { bot, client: cell, bot_user_id: OnceCell::new() }
  }

  /// The client every platform call posts through, built once.
  pub async fn client(&self) -> anyhow::Result<&DiscordClient> {
    self.client.get_or_try_init(|| async { self.bot.client() }).await
  }

  /// The bot's own user id, read from `GET /users/@me` once per adapter.
  async fn bot_user_id(&self) -> anyhow::Result<&str> {
    let client = self.client().await?;
    let id = self
      .bot_user_id
      .get_or_try_init(|| async { Ok::<_, anyhow::Error>(client.get_current_user().await?.id) })
      .await?;
    Ok(id.as_str())
  }

  /// The messages of the thread `origin` names, oldest first: a DM place's reply chain, else the thread's listing.
  pub(crate) async fn listing(&self, origin: &Value) -> anyhow::Result<Vec<Message>> {
    operator_dm::listing(self.client().await?, &self.bot.handles.features, origin).await
  }

  /// The thread's starter message, read from the parent channel. A thread started from a parent-channel message keeps
  /// that message out of its own listing. A 404 means the thread has no starter there, or the starter was deleted: None.
  pub(crate) async fn starter_message(
    &self,
    origin: &DiscordOrigin,
  ) -> anyhow::Result<Option<Message>> {
    let client = self.client().await?;
    match client.get_message(&origin.parent_channel_id, &origin.thread_id).await {
      Ok(message) => Ok(Some(message)),
      Err(error) if is_not_found(&error) => Ok(None),
      Err(error) => Err(error),
    }
  }
}

impl ThreadAdapter for DiscordThreadAdapter {
  fn platform(&self) -> &ThreadPlatform {
    &DISCORD
  }

  /// Post the reply into its thread, which is started from its message first when a whole-channel reply answers a
  /// message that has no thread yet. The nonce and the posted message are recorded as the session's own posts.
  fn post<'a>(
    &'a self,
    address: &'a Value,
    text: &'a str,
    post_key: &'a str,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let thread = str_field(address, THREAD_ID)?;
      if operator_dm::is_dm(address) {
        let (client, features) = (self.client().await?, &self.bot.handles.features);
        return operator_dm::post(client, features, address, text, post_key, session_id).await;
      }
      own_post::record_post(&self.bot.handles.features, &DISCORD, &nonce_of(post_key), session_id)
        .await?;
      let client = self.client().await?;
      ensure_thread(client, address).await?;
      let created = client.create_message_with_post_key(thread, text, post_key).await?;
      let posted = created["id"].as_str().context("the created Discord message names no id")?;
      own_post::record_post(&self.bot.handles.features, &DISCORD, posted, session_id).await?;
      Ok(())
    })
  }

  /// The session that posted `message`: a live gateway message is matched by the nonce its post was sent with, and any
  /// message by its id. A message neither record names is someone else's post.
  fn own_post_session(&self, message: &ThreadMessage) -> Result<Option<String>, ThreadReplyError> {
    if let Some(nonce) = message.metadata.as_ref().and_then(|metadata| metadata["nonce"].as_str())
      && let Some(session) = own_post::posted_session(&self.bot.handles.features, &DISCORD, nonce)?
    {
      return Ok(Some(session));
    }
    own_post::posted_session(&self.bot.handles.features, &DISCORD, &message.id)
  }

  /// Whether `message` is the bot's own, by its author. A person's message never is, so only a bot-authored message
  /// reads the bot's user id. This identifies a post that predates the session record `own_post_session` reads.
  fn is_bot_post<'a>(
    &'a self,
    message: &'a ThreadMessage,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      if message.bot_id.is_none() {
        return Ok(false);
      }
      let bot_user_id = self.bot_user_id().await.map_err(ThreadReplyError::failure)?;
      Ok(message.user.as_deref() == Some(bot_user_id))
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
      let bot_user_id = self.bot_user_id().await?;
      let thread = match messages {
        Some(messages) => messages.to_vec(),
        None => self.listing(address).await?.iter().map(thread_message).collect(),
      };
      post_lookup::holds_post(address, &thread, bot_user_id, text, created_after)
    })
  }

  fn add_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let channel = str_field(block, CHANNEL_ID)?;
      let message = str_field(block, DISCORD.mention_key)?;
      self.client().await?.add_reaction(channel, message, ACK_EMOJI).await
    })
  }

  fn remove_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let channel = str_field(block, CHANNEL_ID)?;
      let message = str_field(block, DISCORD.mention_key)?;
      self.client().await?.remove_own_reaction(channel, message, ACK_EMOJI).await
    })
  }

  fn read_thread<'a>(
    &'a self,
    origin: &'a Value,
    _config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, anyhow::Result<Vec<ThreadMessage>>> {
    Box::pin(async move {
      let channel_target = origin.get(CHANNEL_ID).and_then(Value::as_str).is_some_and(|channel| {
        origin.get(PARENT_CHANNEL_ID).and_then(Value::as_str) == Some(channel)
      });
      let listing = self.listing(origin).await;
      let origin = origin_of(origin)?;
      let client = self.client().await?;
      let messages = match listing {
        Ok(messages) => messages,
        Err(error) if channel_target && is_not_found(&error) => {
          vec![client.get_message(&origin.parent_channel_id, &origin.thread_id).await?]
        }
        Err(error) => return Err(error),
      };
      Ok(
        messages
          .iter()
          .filter(|message| listener_intake::is_new_message(message))
          .map(thread_message)
          .collect(),
      )
    })
  }

  /// The thread's listing with its starter in front when the listing lacks it. A deleted starter stays absent, so the
  /// freshness check refuses the answered message by name.
  fn read_for_reply<'a>(
    &'a self,
    origin: &'a Value,
    config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, anyhow::Result<Vec<ThreadMessage>>> {
    Box::pin(async move {
      let mut messages = self.read_thread(origin, config).await?;
      // A DM chain's listing already starts at its root.
      if operator_dm::is_dm(origin) {
        return Ok(messages);
      }
      let origin = origin_of(origin)?;
      if !messages.iter().any(|message| message.id == origin.thread_id)
        && let Some(starter) = self.starter_message(&origin).await?
        && listener_intake::is_new_message(&starter)
      {
        messages.insert(0, thread_message(&starter));
      }
      Ok(messages)
    })
  }

  fn operator_present<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let config = self.bot.handles.features.config.get().map_err(ThreadReplyError::failure)?;
      let operators = &config.section::<DiscordConfig>(NAME).allowed_users;
      let client = self.client().await.map_err(ThreadReplyError::failure)?;
      let guild_id = str_field(address, GUILD_ID).map_err(ThreadReplyError::failure)?;
      let parent_channel_id =
        str_field(address, PARENT_CHANNEL_ID).map_err(ThreadReplyError::failure)?;
      presence::operator_present(client, guild_id, parent_channel_id, operators)
        .await
        .map_err(ThreadReplyError::failure)
    })
  }

  fn open_operator_dm<'a>(
    &'a self,
    text: &'a str,
    post_key: &'a str,
    session_id: &'a str,
  ) -> BoxFuture<'a, Result<Option<OperatorDm>, ThreadReplyError>> {
    Box::pin(async move {
      let client = self.client().await.map_err(ThreadReplyError::failure)?;
      let features = &self.bot.handles.features;
      operator_dm::open(client, features, text, post_key, session_id).await.map(Some)
    })
  }

  fn dm_summon<'a>(
    &'a self,
    origin: &'a Value,
    message_id: &'a str,
  ) -> BoxFuture<'a, Result<DmSummon, ThreadReplyError>> {
    Box::pin(async move {
      let origin = origin_of(origin).map_err(ThreadReplyError::failure)?;
      Ok(DmSummon {
        session_id: summon_session_id(&origin.guild_id, &origin.thread_id),
        block: json!({
          (GUILD_ID): origin.guild_id,
          (PARENT_CHANNEL_ID): origin.parent_channel_id,
          (CHANNEL_ID): origin.parent_channel_id,
          (THREAD_ID): origin.thread_id,
          (MENTION_ID): message_id,
        }),
      })
    })
  }

  fn is_operator_dm<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async move {
      let client = self.client().await.map_err(ThreadReplyError::failure)?;
      operator_dm::is_operator_place(client, &self.bot.handles.features, address).await
    })
  }

  fn address_of(&self, origin: &Value) -> Value {
    let parsed = origin_of(origin)
      .expect("a stored discord_origin names its guild, parent channel and thread");
    let fallback = operator_dm::default_channel(origin, &parsed);
    let channel = origin.get(CHANNEL_ID).and_then(Value::as_str).unwrap_or(fallback);
    json!({
      (GUILD_ID): parsed.guild_id,
      (PARENT_CHANNEL_ID): parsed.parent_channel_id,
      (THREAD_ID): parsed.thread_id,
      (CHANNEL_ID): channel,
    })
  }

  fn log_fields(&self, address: &Value) -> Value {
    json!({"guild": address[GUILD_ID], "thread": address[THREAD_ID]})
  }
}

/// The name of a thread a whole-channel reply starts from its message.
const REPLY_THREAD_NAME: &str = "CharlieBot";

/// Start the thread a reply answers, when the address's thread does not exist yet. A thread started from a message has
/// that message's id, so a channel's message names its thread before anyone replies in it.
async fn ensure_thread(client: &DiscordClient, address: &Value) -> anyhow::Result<()> {
  let thread = str_field(address, THREAD_ID)?;
  match client.get_channel(thread).await {
    Ok(_) => Ok(()),
    Err(error) if is_not_found(&error) => {
      let parent = str_field(address, PARENT_CHANNEL_ID)?;
      client.start_thread_from_message(parent, thread, REPLY_THREAD_NAME).await?;
      Ok(())
    }
    Err(error) => Err(error),
  }
}

/// The session's origin as the adapter reads it. The slot validator has checked its fields on every write.
fn origin_of(origin: &Value) -> anyhow::Result<DiscordOrigin> {
  serde_json::from_value(origin.clone()).context("discord_origin is not a Discord origin")
}

/// A string field of a stored block or address.
fn str_field<'a>(object: &'a Value, name: &str) -> anyhow::Result<&'a str> {
  object
    .get(name)
    .and_then(Value::as_str)
    .with_context(|| format!("the Discord block names no {name}"))
}

/// One gateway `MESSAGE_CREATE` payload accepted or dropped (`handle_message_create`). A message in a place a session
/// listens to lands there, from anyone (`listener_intake`). Otherwise an `@` from an allowed person is a summon.
pub async fn handle_message_create(
  message: &Value,
  handles: &Arc<Handles>,
  client: Arc<DiscordClient>,
  bot_user_id: &str,
) -> anyhow::Result<Option<String>> {
  let features = &handles.features;
  let config = features.config.get()?;
  let allowed_users = &config.section::<DiscordConfig>(NAME).allowed_users;
  let channel_id = required_text(message, CHANNEL_ID)?;
  let message_id = required_text(message, "id")?;
  let author_id = message.get("author").and_then(|author| author.get("id")).and_then(Value::as_str);
  let mentioned = mention_ids(message).contains(&bot_user_id);
  let guild_id = message.get(GUILD_ID).and_then(Value::as_str);

  let Some(guild_id) = guild_id else {
    if !eligible_gateway_message(message, allowed_users) {
      return Ok(None);
    }
    let adapter = listener_adapter(handles, client.as_ref().clone());
    if let Some(taken) = listener_intake::accept_dm(&adapter, handles, &client, message).await? {
      return Ok(taken);
    }
    if mentioned {
      client
        .create_message_with_post_key(channel_id, DM_NOTICE, &format!("discord-dm:{message_id}#1"))
        .await?;
      // The eligibility check admits only an author listed in `allowed_users`, so the id is present. The log
      // consumer matches the bare id, not the `Option` debug form.
      let author = author_id.context("an eligible gateway message carries its author id")?;
      tracing::info!(event = "discord_dm_notice_posted", channel = channel_id, user = author);
    }
    return Ok(None);
  };

  let adapter = listener_adapter(handles, client.as_ref().clone());
  if let Some(session) = listener_intake::accept_gateway_message(
    &adapter, handles, &client, message, guild_id, mentioned,
  )
  .await?
  {
    return Ok(Some(session));
  }
  if !mentioned || !eligible_gateway_message(message, allowed_users) {
    return Ok(None);
  }

  let channel = client.get_channel(channel_id).await?;
  let (thread_id, parent_channel_id, parent) = match channel.kind {
    10..=12 => {
      let parent_channel_id =
        channel.parent_id.as_deref().context("a Discord thread channel has no parent_id")?;
      (
        channel_id.to_string(),
        parent_channel_id.to_string(),
        client.get_channel(parent_channel_id).await?,
      )
    }
    0 | 5 => {
      let content = required_text(message, "content")?;
      let thread =
        client.start_thread_from_message(channel_id, message_id, &thread_name(content)).await?;
      (thread.id, channel_id.to_string(), channel)
    }
    channel_type => {
      tracing::info!(
        event = "discord_mention_dropped_channel_type",
        guild = guild_id,
        channel = channel_id,
        channel_type,
      );
      return Ok(None);
    }
  };

  let parent_name = parent.name.as_deref().context("a Discord parent channel has no name")?;
  let session_id = summon_session_id(guild_id, &thread_id);
  let origin = json!({
    (GUILD_ID): guild_id,
    (PARENT_CHANNEL_ID): parent_channel_id,
    (THREAD_ID): thread_id,
  });
  let block = json!({
    (GUILD_ID): guild_id,
    (CHANNEL_ID): channel_id,
    (THREAD_ID): thread_id,
    (MENTION_ID): message_id,
  });
  let content =
    thread_entry::summon_content(&DISCORD, message.get("content").and_then(Value::as_str));
  let author: User = serde_json::from_value(
    message.get("author").context("a Discord mention carries no author")?.clone(),
  )?;
  let sender = adapter
    .sender_label(&ThreadMessage {
      id: message_id.to_string(),
      user: author_id.map(str::to_string),
      text: String::new(),
      created_at: None,
      metadata: None,
      bot_id: None,
      author_name: Some(listener_intake::display_name(&author)),
    })
    .await?;
  Ok(Some(
    thread_entry::accept_summon(
      &adapter,
      handles,
      Summon {
        session_id: &session_id,
        label: &format!("Discord #{parent_name}"),
        origin: &origin,
        block: &block,
        content: &content,
        user: author_id,
        sender: &sender,
        // The eligibility check above admits only an allowed author, so the summoner is the operator.
        role: SenderRole::Operator,
      },
    )
    .await?,
  ))
}

/// Whether a raw gateway message is a human-authored plain message or reply from an allowed user.
fn eligible_gateway_message(message: &Value, allowed_users: &IndexMap<String, String>) -> bool {
  let author = message.get("author").filter(|value| !value.is_null());
  let bot = author
    .and_then(|author| author.get("bot"))
    .is_some_and(|value| !value.is_null() && value != &Value::Bool(false));
  let webhook = message.get("webhook_id").is_some_and(|value| !value.is_null());
  let kind = message.get("type").and_then(Value::as_i64);
  let user = author.and_then(|author| author.get("id")).and_then(Value::as_str);
  !bot
    && !webhook
    && matches!(kind, Some(0 | 19))
    && user.is_some_and(|user| allowed_users.contains_key(user))
}

/// The user ids in the message's `mentions` objects.
fn mention_ids(message: &Value) -> Vec<&str> {
  message
    .get("mentions")
    .and_then(Value::as_array)
    .into_iter()
    .flatten()
    .filter_map(|mention| mention.get("id").and_then(Value::as_str))
    .collect()
}

/// The thread name made from the mention's content.
fn thread_name(content: &str) -> String {
  let stripped = MENTION_TOKEN_RE.replace_all(content, "");
  let name: String =
    str_methods::collapse_whitespace(&stripped).chars().take(THREAD_NAME_CHARS).collect();
  if name.is_empty() { "CharlieBot".to_string() } else { name }
}

/// A string field on one gateway payload.
fn required_text<'a>(message: &'a Value, field: &str) -> anyhow::Result<&'a str> {
  message
    .get(field)
    .and_then(Value::as_str)
    .with_context(|| format!("Discord message has no string {field}"))
}

/// The queued Discord summons reported lost across a restart (`backfill_lost_summons`).
pub async fn backfill_lost_summons(handles: &Arc<Handles>) -> anyhow::Result<usize> {
  let _features = &handles.features;
  let bot = Bot::new(Arc::clone(handles), api_base_of(&handles.features));
  Ok(thread_entry::backfill_lost_summons(&bot.adapter(), handles).await?)
}

/// The gateway intent and per-guild permissions checked once for a service start.
async fn preflight(client: &DiscordClient) -> anyhow::Result<bool> {
  let application = client.get_current_application().await?;
  if !crate::platforms::discord::discord_client::message_content_intent_enabled(application.flags) {
    tracing::error!(event = "discord_listener_message_content_intent_off");
    return Ok(false);
  }
  for guild in client.list_current_user_guilds().await? {
    let permissions = guild
      .permissions
      .parse::<u64>()
      .context("Discord guild permissions are not an unsigned integer")?;
    let missing = crate::platforms::discord::discord_client::missing_permissions(permissions);
    if !missing.is_empty() {
      tracing::error!(event = "discord_listener_missing_permissions", guild = guild.id, missing = ?missing);
    }
  }
  Ok(true)
}

/// The Discord gateway listener's run, until a stop close code arrives (`run_listener`).
pub(crate) async fn run_listener(handles: Arc<Handles>) -> anyhow::Result<()> {
  let features = Arc::clone(&handles.features);
  let bot = Bot::new(Arc::clone(&handles), api_base_of(&handles.features));
  let client = Arc::new(bot.client()?);
  let credentials = features.credentials.get()?;
  let token = crate::platforms::discord::config::require_bot_token(&credentials)?;
  run_listener_loop(handles, client, token, ws_client::Settings::from_env()).await
}

async fn run_listener_loop(
  handles: Arc<Handles>,
  client: Arc<DiscordClient>,
  token: String,
  settings: ws_client::Settings,
) -> anyhow::Result<()> {
  let _features = Arc::clone(&handles.features);
  run_listener_loop_with_initial_backoff(handles, client, token, settings, INITIAL_BACKOFF).await
}

async fn run_listener_loop_with_initial_backoff(
  handles: Arc<Handles>,
  client: Arc<DiscordClient>,
  token: String,
  settings: ws_client::Settings,
  initial_backoff: Duration,
) -> anyhow::Result<()> {
  let _features = Arc::clone(&handles.features);
  if !preflight(&client).await? {
    return Ok(());
  }
  let options = socket_options();
  let mut backoff = Backoff::new(initial_backoff);
  let mut retry = CatchUpRetry::default();
  loop {
    let url = match client.get_gateway_url().await {
      Ok(url) => url,
      Err(error) => {
        tracing::warn!(event = "discord_listener_connect_failed", error = %error);
        backoff.wait().await;
        continue;
      }
    };
    let url = format!("{url}/?v=10&encoding=json");
    let (sender, receiver) = match ws_client::connect(&url, &options, &settings).await {
      Ok(connection) => connection,
      Err(error) => {
        tracing::warn!(event = "discord_listener_connect_failed", error = %error);
        backoff.wait().await;
        continue;
      }
    };

    let result =
      run_connection(&sender, receiver, &token, &handles, Arc::clone(&client), &mut retry).await;
    let close = sender.close().await;
    let result = match (result, close) {
      (Err(error), Err(close_error)) if !is_closed(&close_error) => {
        tracing::warn!(event = "discord_listener_connection_close_failed", error = %close_error);
        Err(error)
      }
      (Err(error), _) => Err(error),
      (Ok(_exit), Err(error)) if !is_closed(&error) => Err(error.into()),
      (Ok(exit), _) => Ok(exit),
    };

    match result {
      Ok(ConnectionExit::Stopped { code }) => {
        tracing::error!(event = "discord_listener_stopped", code, reason = stop_reason(code));
        return Ok(());
      }
      Ok(ConnectionExit::Dropped { error, saw_ready }) => {
        tracing::warn!(event = "discord_listener_connection_dropped", error);
        reconnect_backoff_after_drop(&mut backoff, saw_ready);
      }
      Err(error) => tracing::warn!(event = "discord_listener_connection_dropped", error = %error),
    }
    backoff.wait().await;
  }
}

#[derive(Debug)]
enum ConnectionExit {
  Stopped { code: u16 },
  Dropped { error: String, saw_ready: bool },
}

struct HeartbeatSchedule {
  interval: Duration,
  deadline: Instant,
  acknowledged: bool,
}

impl HeartbeatSchedule {
  fn new(interval: Duration, deadline: Instant) -> Self {
    Self { interval, deadline, acknowledged: true }
  }

  fn deadline(&self) -> Instant {
    self.deadline
  }

  fn begin(&mut self) -> bool {
    if !self.acknowledged {
      return false;
    }
    self.acknowledged = false;
    true
  }

  fn sent_at(&mut self, now: Instant) {
    self.deadline = now + self.interval;
  }

  fn acknowledge(&mut self) {
    self.acknowledged = true;
  }
}

async fn run_connection(
  sender: &Sender,
  mut receiver: Receiver,
  token: &str,
  handles: &Arc<Handles>,
  client: Arc<DiscordClient>,
  retry: &mut CatchUpRetry,
) -> anyhow::Result<ConnectionExit> {
  let _features = &handles.features;
  let hello = match receive_json(&mut receiver, false).await? {
    Ok(hello) => hello,
    Err(exit) => return Ok(exit),
  };
  if hello.get("op").and_then(Value::as_u64) != Some(10) {
    tracing::warn!(event = "discord_listener_expected_hello", received = ?hello.get("op"));
  }
  let interval_ms = hello
    .get("d")
    .and_then(|data| data.get("heartbeat_interval"))
    .and_then(Value::as_u64)
    .context("Discord HELLO has no integer heartbeat_interval")?;
  let interval = Duration::from_millis(interval_ms);
  let mut heartbeat = HeartbeatSchedule::new(interval, Instant::now() + heartbeat_delay(interval)?);
  let mut last_sequence = Value::Null;
  let mut saw_ready = false;
  let mut bot_user_id = String::new();

  if let Err(error) = sender.send(WsMessage::Text(identify_payload(token).to_string())).await {
    return closed_exit(error, saw_ready);
  }

  loop {
    tokio::select! {
      _ = tokio::time::sleep_until(heartbeat.deadline()) => {
        if !heartbeat.begin() {
          let close = WsMessage::Close(Some(CloseFrame { code: 4000, reason: String::new() }));
          if let Err(error) = sender.send(close).await {
            return closed_exit(error, saw_ready);
          }
          return Ok(ConnectionExit::Dropped {
            error: "gateway heartbeat was not acknowledged".to_string(),
            saw_ready,
          });
        }
        if let Err(error) = sender.send(WsMessage::Text(json!({"op": 1, "d": last_sequence}).to_string())).await {
        return closed_exit(error, saw_ready);
        }
        heartbeat.sent_at(Instant::now());
      }
      incoming = receive_json(&mut receiver, saw_ready) => {
        let payload = match incoming? {
          Ok(payload) => payload,
          Err(exit) => return Ok(exit),
        };
        if payload.get("s").is_some_and(|sequence| !sequence.is_null()) {
          last_sequence = payload["s"].clone();
        }
        match payload.get("op").and_then(Value::as_u64) {
          Some(1) => {
            if let Err(error) = sender.send(WsMessage::Text(json!({"op": 1, "d": last_sequence}).to_string())).await {
          return closed_exit(error, saw_ready);
            }
          }
          Some(11) => heartbeat.acknowledge(),
          Some(7 | 9) => {
            let op = payload["op"].as_u64().expect("the reconnect op was matched");
            return Ok(ConnectionExit::Dropped { error: format!("gateway op {op}"), saw_ready });
          }
          Some(0) if payload.get("t").and_then(Value::as_str) == Some("READY") => {
            saw_ready = true;
            bot_user_id = payload
              .get("d")
              .and_then(|data| data.get("user"))
              .and_then(|user| user.get("id"))
              .and_then(Value::as_str)
              .context("Discord READY has no bot user id")?
              .to_string();
            tracing::info!(event = "discord_listener_connected");
            let adapter = listener_adapter(handles, client.as_ref().clone());
            listener_intake::backfill_on_connect(&adapter, handles, &client, retry).await?;
          }
          Some(0) if payload.get("t").and_then(Value::as_str) == Some("MESSAGE_CREATE") => {
            let message = payload.get("d").context("Discord MESSAGE_CREATE has no data")?;
            let result = handle_message_create(message, handles, Arc::clone(&client), &bot_user_id).await;
            match result {
              Ok(session) => tracing::info!(
                event = "discord_listener_message_handled",
                channel = ?message.get(CHANNEL_ID),
                session = ?session,
              ),
              Err(error) => tracing::error!(
                event = "discord_listener_message_handle_failed",
                channel = ?message.get(CHANNEL_ID),
                error = %error,
              ),
            }
          }
          _ => {}
        }
      }
    }
  }
}

async fn receive_json(
  receiver: &mut Receiver,
  saw_ready: bool,
) -> anyhow::Result<Result<Value, ConnectionExit>> {
  loop {
    match receiver.recv().await {
      None => {
        return Ok(Err(ConnectionExit::Dropped {
          error: "gateway connection closed".to_string(),
          saw_ready,
        }));
      }
      Some(Err(error)) => return Ok(Err(closed_exit(error, saw_ready)?)),
      Some(Ok(WsMessage::Text(text))) => return Ok(Ok(serde_json::from_str(&text)?)),
      Some(Ok(WsMessage::Binary(bytes))) => return Ok(Ok(serde_json::from_slice(&bytes)?)),
      Some(Ok(WsMessage::Close(_))) => continue,
    }
  }
}

fn closed_exit(error: ws_client::Error, saw_ready: bool) -> anyhow::Result<ConnectionExit> {
  let ws_client::Error::ConnectionClosed { received, sent, .. } = &error else {
    return Err(error.into());
  };
  let code = received.as_ref().or(sent.as_ref()).map(|close| close.code);
  if let Some(code) = code.filter(|code| stop_reason(*code).is_some()) {
    return Ok(ConnectionExit::Stopped { code });
  }
  Ok(ConnectionExit::Dropped { error: error.to_string(), saw_ready })
}

fn is_closed(error: &ws_client::Error) -> bool {
  matches!(error, ws_client::Error::ConnectionClosed { .. })
}

fn stop_reason(code: u16) -> Option<&'static str> {
  STOP_CLOSE_CODES.iter().find_map(|(candidate, reason)| (*candidate == code).then_some(*reason))
}

fn identify_payload(token: &str) -> Value {
  let os = match std::env::consts::OS {
    "macos" => "darwin",
    "windows" => "win32",
    other => other,
  };
  json!({
    "op": 2,
    "d": {
      "token": token,
      "intents": INTENTS,
      "properties": {"os": os, "browser": "charlie-bot", "device": "charlie-bot"},
    },
  })
}

fn heartbeat_delay(interval: Duration) -> anyhow::Result<Duration> {
  let mut bytes = [0_u8; 8];
  getrandom::fill(&mut bytes)?;
  let random = u64::from_ne_bytes(bytes);
  let nanos = ((interval.as_nanos() * u128::from(random)) >> 64) as u64;
  Ok(Duration::from_nanos(nanos))
}

/// A connection that reached READY restarts the reconnect delay; one that never did keeps the delay it has.
fn reconnect_backoff_after_drop(backoff: &mut Backoff, saw_ready: bool) {
  if saw_ready {
    backoff.reset();
  }
}

#[cfg(test)]
#[path = "discord_listener_tests.rs"]
mod tests;
