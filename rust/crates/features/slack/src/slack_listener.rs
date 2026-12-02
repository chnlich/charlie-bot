//! Slack Socket Mode events and the Slack face of the shared thread core.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use charliebot_chat_threads::channel_service::ChannelListener;
use charliebot_chat_threads::listener_connection::{CLOSE_TIMEOUT, INITIAL_BACKOFF, next_backoff};
use charliebot_chat_threads::summon::{self, SLACK_NAMESPACE};
use charliebot_chat_threads::thread_entry::{
  self, Summon, ThreadAdapter, ThreadMessage, ThreadPlatform, ThreadReplyError,
};
use charliebot_compat::ws_client::{self, Message, Options, Receiver, Sender, WEBSOCKETS_16_DEFAULTS};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::text_repr::is_truthy;
use charliebot_registry::FeatureContext;
use charliebot_triggers::triggers::TriggerManager;
use futures_util::future::BoxFuture;
use http::StatusCode;
use serde_json::{Map, Value, json};

use crate::colleague::{SENDER_USER_ID, colleague_admitted, notify_handler_failure, sent_by};
use crate::config::SlackConfig;
pub use crate::slack_client::SlackClient;
use crate::thread_contract::SLACK;

const ACCEPTANCE_REACTION: &str = "eyes";
const APP_MENTION_CHECK: &str = "app_mention handler";
const THREAD_MESSAGE_CHECK: &str = "thread message handler";

/// The deterministic session id for a Slack thread.
pub fn summon_session_id(team_id: &str, channel_id: &str, thread_ts: &str) -> String {
  summon::summon_session_id(SLACK_NAMESPACE, &SLACK, &[team_id, channel_id, thread_ts])
}

/// The acceptance of one allowed `app_mention`, which persists the summon and starts its round. `team_id` is the
/// envelope's top-level `team_id`. A failure for a listed sender sends the owner one DM.
pub async fn handle_app_mention(
  event: &Value,
  team_id: Option<&str>,
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let slack_config = config.section::<SlackConfig>("slack");
  let thread_ts = truthy_text(event.get("thread_ts")).or_else(|| truthy_text(event.get("ts")));
  let user = event.get("user").and_then(Value::as_str);
  let is_operator = user.is_some_and(|user| slack_config.allowed_user_ids.iter().any(|allowed| allowed == user));
  let is_colleague = user.is_some_and(|user| slack_config.colleague_user_ids.iter().any(|id| id == user));

  if event.get("type").and_then(Value::as_str) != Some("app_mention") || !(is_operator || is_colleague) {
    tracing::debug!(
      event = "slack_mention_dropped",
      channel = ?event.get("channel"),
      thread_ts = ?thread_ts,
      slack_user = ?user,
    );
    return Ok(None);
  }
  let user = user.expect("a listed mention has a user");
  let result = accept_app_mention(event, team_id, features, &client, slack_config, user, is_colleague).await;
  if let Err(error) = &result {
    notify_handler_failure(features, APP_MENTION_CHECK, event, user, error).await;
  }
  result
}

async fn accept_app_mention(
  event: &Value,
  team_id: Option<&str>,
  features: &Arc<FeatureContext>,
  client: &Arc<SlackClient>,
  slack_config: &SlackConfig,
  user: &str,
  is_colleague: bool,
) -> Result<Option<String>, ThreadReplyError> {
  let channel_id = required_text(event, "channel")?;
  let thread_ts = truthy_text(event.get("thread_ts"))
    .or_else(|| truthy_text(event.get("ts")))
    .ok_or_else(|| ThreadReplyError::failure("Slack app_mention has no ts"))?;
  let mention_ts = required_text(event, "ts")?;
  let team_id = required_team_id(team_id)?;
  let session_id = summon_session_id(team_id, channel_id, thread_ts);
  if is_colleague
    && !colleague_admitted(features, client, slack_config, channel_id, thread_ts, user, Some(&session_id)).await
  {
    return Ok(None);
  }
  let label = format!("Slack #{}", client.get_channel_name(channel_id).await.as_deref().unwrap_or(channel_id));
  let origin = json!({"team_id": team_id, "channel_id": channel_id, "thread_ts": thread_ts});
  let block = json!({
    "channel_id": channel_id,
    "thread_ts": thread_ts,
    "mention_ts": mention_ts,
    (SENDER_USER_ID): user,
  });
  let content = thread_entry::summon_content(&SLACK, event.get("text").and_then(Value::as_str));
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(client)));
  let result = thread_entry::accept_summon(
    &adapter,
    features,
    Summon {
      session_id: &session_id,
      label: &label,
      origin: &origin,
      block: &block,
      content: &content,
      user: Some(user),
    },
  )
  .await?;
  Ok(Some(result))
}

/// The acceptance of one thread message, which arms its followed session when the message is eligible. A colleague's
/// message arms it only when the admission check passes. `team_id` is the envelope's top-level `team_id`. A failure
/// for a listed sender sends the owner one DM.
pub async fn handle_thread_message(
  event: &Value,
  team_id: Option<&str>,
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  if event.get("subtype").is_some_and(|subtype| !subtype.is_null()) {
    return Ok(None);
  }
  let Some(thread_ts) = truthy_text(event.get("thread_ts")) else {
    return Ok(None);
  };
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let slack_config = config.section::<SlackConfig>("slack");
  let is_operator = sent_by(event, &slack_config.allowed_user_ids);
  let is_colleague = sent_by(event, &slack_config.colleague_user_ids);
  if !is_operator && !is_colleague {
    return Ok(None);
  }
  let sender = event.get("user").and_then(Value::as_str).expect("a listed message has a user");
  let result = accept_thread_message(event, thread_ts, team_id, features, &client, slack_config, is_colleague).await;
  if let Err(error) = &result {
    notify_handler_failure(features, THREAD_MESSAGE_CHECK, event, sender, error).await;
  }
  result
}

async fn accept_thread_message(
  event: &Value,
  thread_ts: &str,
  team_id: Option<&str>,
  features: &Arc<FeatureContext>,
  client: &Arc<SlackClient>,
  slack_config: &SlackConfig,
  is_colleague: bool,
) -> Result<Option<String>, ThreadReplyError> {
  let channel_id = required_text(event, "channel")?;
  let message_ts = required_text(event, "ts")?;
  let team_id = required_team_id(team_id)?;
  let session_id = summon_session_id(team_id, channel_id, thread_ts);
  if is_colleague {
    let sender = required_text(event, "user")?;
    if !colleague_admitted(features, client, slack_config, channel_id, thread_ts, sender, Some(&session_id)).await {
      return Ok(None);
    }
  }
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(client)));
  let channel_id = channel_id.to_string();
  thread_entry::follow_message(&adapter, features, &session_id, message_ts, move |origin| {
    origin.get("channel_id").and_then(Value::as_str) == Some(&channel_id)
  })
  .await
}

/// The workspace id of an envelope. The listener reads it only from the envelope's top-level `team_id`.
fn required_team_id(team_id: Option<&str>) -> Result<&str, ThreadReplyError> {
  team_id
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::INTERNAL_SERVER_ERROR, "Slack event envelope has no team_id"))
}

/// Backfill unread messages for every followed Slack thread on a socket connection.
pub async fn backfill_followed_threads(
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
) -> Result<usize, ThreadReplyError> {
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), client));
  thread_entry::backfill_followed_threads(&adapter, features).await
}

/// The report of queued Slack summons lost across a restart.
pub async fn backfill_lost_summons(features: &Arc<FeatureContext>) -> Result<usize, ThreadReplyError> {
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::lazy(Arc::clone(features)));
  thread_entry::backfill_lost_summons(&adapter, features).await
}

/// The Socket Mode listener registered with `ChannelService`.
pub(crate) struct SlackListener;

impl ChannelListener for SlackListener {
  fn run_listener(&self, features: Arc<FeatureContext>) -> BoxFuture<'static, Result<()>> {
    Box::pin(async move { run_listener(features).await })
  }

  fn backfill_lost_summons(&self, features: Arc<FeatureContext>) -> BoxFuture<'static, Result<usize>> {
    Box::pin(async move { backfill_lost_summons(&features).await.map_err(anyhow::Error::from) })
  }
}

/// The Socket Mode loop, which runs until the service cancels this task.
pub async fn run_listener(features: Arc<FeatureContext>) -> Result<()> {
  let client = Arc::new(SlackClient::from_features(&features)?);
  let _trigger_manager = features.startup.require::<Arc<TriggerManager>>()?;
  run_listener_loop(features, client, ws_client::Settings::from_env()).await
}

async fn run_listener_loop(
  features: Arc<FeatureContext>,
  client: Arc<SlackClient>,
  ws_settings: ws_client::Settings,
) -> Result<()> {
  run_listener_loop_with_initial_backoff(features, client, ws_settings, INITIAL_BACKOFF).await
}

async fn run_listener_loop_with_initial_backoff(
  features: Arc<FeatureContext>,
  client: Arc<SlackClient>,
  ws_settings: ws_client::Settings,
  initial_backoff: Duration,
) -> Result<()> {
  let mut backoff = initial_backoff;
  let options = Options {
    open_timeout: WEBSOCKETS_16_DEFAULTS.open_timeout,
    close_timeout: Some(CLOSE_TIMEOUT),
    max_size: None,
    ping_interval: WEBSOCKETS_16_DEFAULTS.ping_interval,
    ping_timeout: WEBSOCKETS_16_DEFAULTS.ping_timeout,
  };
  loop {
    let url = match client.open_connection().await {
      Ok(url) => url,
      Err(error) => {
        tracing::warn!(event = "slack_listener_connect_failed", error = %error);
        tokio::time::sleep(backoff).await;
        backoff = next_backoff(backoff);
        continue;
      }
    };
    backoff = initial_backoff;

    match ws_client::connect(&url, &options, &ws_settings).await {
      Ok((sender, receiver)) => {
        let result = serve_socket_mode(&sender, receiver, &features, Arc::clone(&client)).await;
        sender.abort();
        if let Err(error) = result {
          tracing::warn!(event = "slack_listener_connection_dropped", error = %error);
        }
      }
      Err(error) => {
        tracing::warn!(event = "slack_listener_connection_dropped", error = %error);
      }
    }

    tokio::time::sleep(backoff).await;
    backoff = next_backoff(backoff);
  }
}

async fn serve_socket_mode(
  sender: &Sender,
  mut receiver: Receiver,
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
) -> Result<()> {
  expect_hello(&mut receiver).await?;
  tracing::info!(event = "slack_listener_connected");
  backfill_followed_threads(features, Arc::clone(&client)).await?;

  while let Some(message) = receiver.recv().await {
    let envelope = decode_envelope(message?)?;
    let envelope_id = envelope.get("envelope_id");
    if envelope.get("type").and_then(Value::as_str) == Some("disconnect") {
      tracing::info!(event = "slack_listener_disconnect");
      return Ok(());
    }
    tracing::debug!(event = "slack_listener_envelope", envelope_id = ?envelope_id);
    if let Some(envelope_id) = envelope_id.filter(|id| !id.is_null()) {
      sender.send(Message::Text(json!({"envelope_id": envelope_id}).to_string())).await?;
    }

    let inner = (envelope.get("type").and_then(Value::as_str) == Some("events_api"))
      .then(|| envelope.get("payload").filter(|payload| is_truthy(payload)).and_then(|payload| payload.get("event")))
      .flatten();
    let Some(inner) = inner.filter(|event| is_truthy(event)) else {
      continue;
    };
    // The workspace id is the payload's top-level `team_id`: Slack documents it as the workspace the event occurred in.
    let team_id = envelope.get("payload").and_then(|payload| truthy_text(payload.get("team_id")));
    match inner.get("type").and_then(Value::as_str) {
      Some("app_mention") => {
        let channel = inner.get("channel");
        let thread_ts = truthy_text(inner.get("thread_ts")).or_else(|| truthy_text(inner.get("ts")));
        let slack_user = inner.get("user");
        match handle_app_mention(inner, team_id, features, Arc::clone(&client)).await {
          Ok(session) => tracing::info!(
            event = "slack_listener_app_mention_handled",
            channel = ?channel,
            thread_ts = ?thread_ts,
            slack_user = ?slack_user,
            session = ?session,
          ),
          Err(error) => tracing::error!(
            event = "slack_listener_app_mention_handle_failed",
            channel = ?channel,
            thread_ts = ?thread_ts,
            slack_user = ?slack_user,
            error = %error,
          ),
        }
      }
      Some("message") => {
        if let Err(error) = handle_thread_message(inner, team_id, features, Arc::clone(&client)).await {
          tracing::error!(
            event = "slack_listener_message_handle_failed",
            channel = ?inner.get("channel"),
            thread_ts = ?inner.get("thread_ts"),
            slack_user = ?inner.get("user"),
            error = %error,
          );
        }
      }
      _ => {}
    }
  }
  Ok(())
}

async fn expect_hello(receiver: &mut Receiver) -> Result<()> {
  let message = receiver.recv().await.context("Socket Mode connection ended before hello")??;
  let envelope = decode_envelope(message)?;
  let received = envelope.get("type").and_then(Value::as_str);
  if received != Some("hello") {
    tracing::warn!(event = "slack_listener_expected_hello", received = ?received);
  }
  Ok(())
}

fn decode_envelope(message: Message) -> Result<Value> {
  match message {
    Message::Text(text) => serde_json::from_str(&text).context("Socket Mode frame is not JSON"),
    Message::Binary(bytes) => serde_json::from_slice(&bytes).context("Socket Mode frame is not JSON"),
    Message::Close(frame) => bail!("Socket Mode closed before the next event: {frame:?}"),
  }
}

fn required_text<'a>(event: &'a Value, field: &str) -> Result<&'a str, ThreadReplyError> {
  event
    .get(field)
    .and_then(Value::as_str)
    .ok_or_else(|| ThreadReplyError::failure(format!("Slack event has no string {field}")))
}

fn truthy_text(value: Option<&Value>) -> Option<&str> {
  value.and_then(Value::as_str).filter(|text| !text.is_empty())
}

/// The Slack implementation of the shared thread adapter.
pub(crate) struct SlackThreadAdapter {
  features: Arc<FeatureContext>,
  client: Mutex<Option<Arc<SlackClient>>>,
  identity: Mutex<Option<Value>>,
}

impl SlackThreadAdapter {
  pub(crate) fn lazy(features: Arc<FeatureContext>) -> Self {
    Self { features, client: Mutex::new(None), identity: Mutex::new(None) }
  }

  pub(crate) fn with_client(features: Arc<FeatureContext>, client: Arc<SlackClient>) -> Self {
    Self { features, client: Mutex::new(Some(client)), identity: Mutex::new(None) }
  }

  fn client(&self) -> Result<Arc<SlackClient>> {
    let mut client = self.client.lock().expect("the Slack adapter client slot is never poisoned");
    if client.is_none() {
      *client = Some(Arc::new(SlackClient::from_features(&self.features)?));
    }
    Ok(Arc::clone(client.as_ref().expect("the Slack adapter client is initialized")))
  }
}

impl ThreadAdapter for SlackThreadAdapter {
  fn platform(&self) -> &ThreadPlatform {
    &SLACK
  }

  fn post<'a>(&'a self, address: &'a Value, text: &'a str, post_key: &'a str) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      self
        .client()?
        .post_message(object_text(address, "channel_id"), text, object_text(address, "thread_ts"), post_key)
        .await?;
      Ok(())
    })
  }

  fn find_own_post_by_key<'a>(
    &'a self,
    address: &'a Value,
    post_key: &'a str,
    _text: &'a str,
    _created_after: &'a str,
    messages: Option<&'a [ThreadMessage]>,
  ) -> BoxFuture<'a, Result<bool>> {
    Box::pin(async move {
      let client = self.client()?;
      let cached_identity = self.identity.lock().expect("the Slack identity slot is never poisoned").clone();
      let identity = match cached_identity {
        Some(identity) => identity,
        None => {
          let identity = client.auth_test().await?;
          *self.identity.lock().expect("the Slack identity slot is never poisoned") = Some(identity.clone());
          identity
        }
      };
      let thread = match messages {
        Some(messages) => messages.to_vec(),
        None => client
          .get_thread_replies(object_text(address, "channel_id"), object_text(address, "thread_ts"))
          .await?
          .into_iter()
          .map(|message| -> Result<ThreadMessage> {
            Ok(ThreadMessage {
              id: message.get("ts").and_then(Value::as_str).context("Slack thread message has no ts")?.to_string(),
              user: message.get("user").and_then(Value::as_str).map(str::to_string),
              text: message.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
              created_at: None,
              metadata: message.get("metadata").cloned(),
              bot_id: message.get("bot_id").and_then(Value::as_str).map(str::to_string),
              eligible: false,
            })
          })
          .collect::<Result<Vec<_>>>()?,
      };
      Ok(thread.iter().any(|message| {
        let is_own = identity
          .get("user_id")
          .and_then(Value::as_str)
          .is_some_and(|user_id| message.user.as_deref() == Some(user_id))
          || identity
            .get("bot_id")
            .and_then(Value::as_str)
            .is_some_and(|bot_id| message.bot_id.as_deref() == Some(bot_id));
        let metadata = message.metadata.as_ref();
        let payload = metadata.and_then(|metadata| metadata.get("event_payload"));
        is_own
          && metadata.and_then(|metadata| metadata.get("event_type")).and_then(Value::as_str) == Some("charliebot_post")
          && payload.and_then(|payload| payload.get("key")).and_then(Value::as_str) == Some(post_key)
      }))
    })
  }

  fn add_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      self
        .client()?
        .add_reaction(object_text(block, "channel_id"), ACCEPTANCE_REACTION, object_text(block, SLACK.mention_key))
        .await?;
      Ok(())
    })
  }

  fn remove_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
      self
        .client()?
        .remove_reaction(object_text(block, "channel_id"), ACCEPTANCE_REACTION, object_text(block, SLACK.mention_key))
        .await?;
      Ok(())
    })
  }

  fn read_thread<'a>(
    &'a self,
    origin: &'a Value,
    config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, Result<Vec<ThreadMessage>>> {
    Box::pin(async move {
      let messages =
        self.client()?.get_thread_replies(object_text(origin, "channel_id"), object_text(origin, "thread_ts")).await?;
      let slack_config = config.section::<SlackConfig>("slack");
      messages
        .iter()
        .map(|message| -> Result<ThreadMessage> {
          let id = message.get("ts").and_then(Value::as_str).context("Slack thread message has no ts")?.to_string();
          let user = message.get("user").and_then(Value::as_str).map(str::to_string);
          let text = message
            .get("text")
            .filter(|value| is_truthy(value))
            .map(charliebot_core::text_repr::value_str)
            .unwrap_or_default();
          Ok(ThreadMessage {
            id,
            user,
            text,
            created_at: None,
            metadata: message.get("metadata").cloned(),
            bot_id: message.get("bot_id").and_then(Value::as_str).map(str::to_string),
            eligible: sent_by(message, &slack_config.allowed_user_ids)
              || sent_by(message, &slack_config.colleague_user_ids),
          })
        })
        .collect()
    })
  }

  fn address_of(&self, origin: &Value) -> Value {
    json!({"channel_id": object_text(origin, "channel_id"), "thread_ts": object_text(origin, "thread_ts")})
  }

  fn log_fields(&self, address: &Value) -> Value {
    let mut fields = Map::new();
    fields.insert("channel".to_string(), Value::String(object_text(address, "channel_id").to_string()));
    fields.insert("thread_ts".to_string(), Value::String(object_text(address, "thread_ts").to_string()));
    Value::Object(fields)
  }
}

fn object_text<'a>(object: &'a Value, field: &str) -> &'a str {
  object.get(field).and_then(Value::as_str).unwrap_or_else(|| panic!("Slack thread data has no string {field}"))
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use charliebot_chat_threads::thread_entry::{ThreadAdapter, ThreadDetail};
  use charliebot_store::metadata::SessionStatus;
  use http::StatusCode;
  use serde_json::json;

  use super::*;
  use crate::test_support::{FakeApi, FixedClientGate, Home, SocketPlan};
  use charliebot_registry::colleague_gate::ColleagueGate;
  use charliebot_tasks::session_archive;

  const TS: &str = "1700000000.000100";
  /// The envelope's top-level `team_id` in these tests. The inner events carry no team field, as Slack sends them.
  const TEAM: &str = "T_TEST";

  fn mention() -> Value {
    json!({"type": "app_mention", "user": "U_ALLOWED", "channel": "C_TEST", "ts": TS})
  }

  async fn wait_until(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
      while !predicate() {
        tokio::task::yield_now().await;
      }
    })
    .await
    .expect("the asynchronous side effect arrives");
  }

  #[tokio::test]
  async fn keyed_slack_post_sends_metadata_for_lookup() {
    let api = FakeApi::start(&[]).await;

    api.client.post_message("C_TEST", "hello", TS, "reply#1").await.unwrap();

    assert_eq!(
      api.posts()[0]["metadata"],
      json!({"event_type": "charliebot_post", "event_payload": {"key": "reply#1"}})
    );
  }

  #[tokio::test]
  async fn slack_thread_reads_request_all_metadata_and_one_hundred_messages() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let adapter = SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client));
    let origin = json!({"channel_id": "C_TEST", "thread_ts": TS});
    let config = home.features.config.get().unwrap();

    adapter.read_eligible(&origin, &config).await.unwrap();

    let replies = api.calls().into_iter().find(|call| call.1 == "/api/conversations.replies").unwrap().2;
    assert_eq!(replies["include_all_metadata"], "true");
    assert_eq!(replies["limit"], "100");
  }

  #[tokio::test]
  async fn allowed_user_creates_session_and_persists_agent_message() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let event = mention();
    let expected_id = summon_session_id("T_TEST", "C_TEST", TS);
    assert_eq!(expected_id, "43570b06-d31a-5613-a2ae-7ba251bdef29");

    let accepted = handle_app_mention(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();
    assert_eq!(accepted.as_deref(), Some(expected_id.as_str()));
    wait_until(|| home.launches().len() == 1 && api.calls().iter().any(|call| call.1 == "/api/reactions.add")).await;

    let metadata = home.features.store.get_session(&expected_id).await.unwrap().unwrap();
    assert!(metadata.name.starts_with("Slack #synthetic-room "), "{}", metadata.name);
    let origin = crate::metadata::slack_origin(&metadata).unwrap().unwrap();
    assert_eq!(
      (origin.team_id.as_str(), origin.channel_id.as_str(), origin.thread_ts.as_str()),
      ("T_TEST", "C_TEST", TS)
    );
    assert_eq!(metadata.group.as_deref(), Some("Slack #synthetic-room"));

    let events = home
      .features
      .store
      .load_chat_events_sync(&expected_id)
      .unwrap()
      .iter()
      .map(charliebot_store::ChatEvent::to_value)
      .collect::<Vec<_>>();
    let summon = events.iter().find(|event| event.get("slack").is_some()).expect("the Slack mention is persisted");
    assert_eq!(summon["content"], SLACK.summon_line);
    assert_eq!(
      summon["slack"],
      json!({"channel_id": "C_TEST", "thread_ts": TS, "mention_ts": TS, "sender_user_id": "U_ALLOWED"}),
    );
    assert_eq!(home.launches()[0].0, expected_id);
    assert_eq!(home.launches()[0].1[0]["id"], summon["id"]);
    assert!(api.posts().is_empty());
    let reactions: Vec<Value> =
      api.calls().into_iter().filter(|call| call.1 == "/api/reactions.add").map(|call| call.2).collect();
    assert_eq!(reactions, [json!({"channel": "C_TEST", "name": "eyes", "timestamp": TS})]);
    assert_eq!(
      api.calls().iter().filter(|call| call.1 == "/api/conversations.info").count(),
      1,
      "the name is resolved once",
    );
    assert_eq!(
      api.calls().iter().filter(|call| call.1 == "/api/conversations.replies").count(),
      1,
      "the summon reads the thread once, for the backlog it carries into its round",
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn duplicate_mention_reuses_one_summon_and_ack() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let event = mention();
    let first = handle_app_mention(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap().unwrap();
    wait_until(|| home.launches().len() == 1 && api.calls().iter().any(|call| call.1 == "/api/reactions.add")).await;
    let second =
      handle_app_mention(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap().unwrap();

    assert_eq!(first, second);
    assert_eq!(home.features.store.list_sessions_readonly(SessionStatus::Active).unwrap().len(), 1,);
    assert_eq!(
      home
        .features
        .store
        .load_chat_events_sync(&first)
        .unwrap()
        .iter()
        .filter(
          |event| event.get("type").and_then(charliebot_store::compact::CompactValue::as_str) == Some("agent_message")
        )
        .count(),
      1,
    );
    assert_eq!(home.launches().len(), 1);
    assert_eq!(api.calls().iter().filter(|call| call.1 == "/api/reactions.add").count(), 1);
    assert_eq!(api.calls().iter().filter(|call| call.1 == "/api/conversations.info").count(), 1);
  }

  #[tokio::test]
  async fn accepted_slack_post_timeout_is_recovered_by_its_metadata_key() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let session = home.thread_session("slack-timeout", TS).await;
    api.set_accepted_post_failure_once();
    let adapter: Arc<dyn ThreadAdapter> =
      Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));

    let reply = charliebot_chat_threads::thread_entry::post_reply_with_request_id(
      &adapter,
      &home.features,
      &session.id,
      "accepted before the response failed",
      Some("timeout-request"),
    )
    .await
    .unwrap();

    assert_eq!(reply["posted"], true);
    assert_eq!(api.posts().len(), 1);
    assert_eq!(
      api.posts()[0]["metadata"],
      json!({"event_type": "charliebot_post", "event_payload": {"key": "timeout-request#1"}})
    );
    let replies = home.features.store.load_chat_events_sync(&session.id).unwrap();
    assert_eq!(replies.iter().filter(|event| event["type"] == SLACK.reply_event_type).count(), 1);
  }

  #[tokio::test]
  async fn retry_after_reply_event_write_failure_finds_the_accepted_post() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let session = home.thread_session("slack-event-write", TS).await;
    let adapter: Arc<dyn ThreadAdapter> =
      Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
    let fault = charliebot_store::write_faults::inject_chat_append_fault(
      &home.features.store,
      SLACK.reply_event_type,
      &[&session.id],
      1,
      5,
    );

    let first = charliebot_chat_threads::thread_entry::post_reply_with_request_id(
      &adapter,
      &home.features,
      &session.id,
      "post before event write",
      Some("write-request"),
    )
    .await;
    assert!(first.is_err());
    assert_eq!(fault.hits(), [charliebot_store::write_faults::Hit::Failed]);
    drop(fault);

    let second = charliebot_chat_threads::thread_entry::post_reply_with_request_id(
      &adapter,
      &home.features,
      &session.id,
      "post before event write",
      Some("write-request"),
    )
    .await
    .unwrap();

    assert_eq!(second["posted"], true);
    assert_eq!(api.posts().len(), 1);
    let replies = home.features.store.load_chat_events_sync(&session.id).unwrap();
    assert_eq!(replies.iter().filter(|event| event["type"] == SLACK.reply_event_type).count(), 1);
  }

  #[tokio::test]
  async fn retry_of_a_partial_slack_reply_posts_only_the_missing_segment() {
    let home = Home::for_thread_reply();
    let api = FakeApi::start(&[]).await;
    let session = home.thread_session("slack-partial", TS).await;
    let adapter: Arc<dyn ThreadAdapter> =
      Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
    let segment = "x".repeat(SLACK.max_post_chars);
    let text = format!("{segment}y");
    api.set_thread_messages(vec![json!({
      "ts": "1700000000.000001",
      "user": "U_BOT",
      "bot_id": "B_BOT",
      "text": segment,
      "metadata": {"event_type": "charliebot_post", "event_payload": {"key": "partial-request#1"}},
    })]);

    let reply = charliebot_chat_threads::thread_entry::post_reply_with_request_id(
      &adapter,
      &home.features,
      &session.id,
      &text,
      Some("partial-request"),
    )
    .await
    .unwrap();

    assert_eq!(reply["chunks"], 2);
    assert_eq!(api.posts().len(), 1);
    assert_eq!(api.posts()[0]["text"], "y");
  }

  const COLLEAGUE: &str = "U_COLLEAGUE";
  const LATER_TS: &str = "1700000000.000200";

  fn colleague_mention() -> Value {
    json!({"type": "app_mention", "user": COLLEAGUE, "channel": "C_TEST", "ts": TS})
  }

  #[tokio::test]
  async fn colleague_mention_in_a_thread_with_the_operator_starts_a_summon_that_records_its_sender() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_thread_messages(vec![json!({"ts": TS, "user": COLLEAGUE, "text": "<@U_ALLOWED> help"})]);
    let expected_id = summon_session_id("T_TEST", "C_TEST", TS);

    let accepted =
      handle_app_mention(&colleague_mention(), Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(accepted.as_deref(), Some(expected_id.as_str()));
    wait_until(|| home.launches().len() == 1).await;
    let events = home
      .features
      .store
      .load_chat_events_sync(&expected_id)
      .unwrap()
      .iter()
      .map(charliebot_store::ChatEvent::to_value)
      .collect::<Vec<_>>();
    let summon = events.iter().find(|event| event.get("slack").is_some()).expect("the colleague mention is persisted");
    assert_eq!(summon["slack"]["sender_user_id"], COLLEAGUE);
  }

  #[tokio::test]
  async fn colleague_mention_in_a_channel_without_the_operator_starts_no_summon() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_OTHER"]]);
    api.set_thread_messages(vec![json!({"ts": TS, "user": COLLEAGUE, "text": "<@U_ALLOWED> help"})]);

    let accepted =
      handle_app_mention(&colleague_mention(), Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(accepted, None);
    assert!(home.features.store.get_session(&summon_session_id("T_TEST", "C_TEST", TS)).await.unwrap().is_none());
    assert!(home.launches().is_empty());
  }

  #[tokio::test]
  async fn a_failed_colleague_summon_admission_sends_one_owner_dm_and_starts_no_summon() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_members_error(json!({"ok": false, "error": "missing_scope", "needed": "mpim:read"}));

    let accepted =
      handle_app_mention(&colleague_mention(), Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(accepted, None);
    assert!(home.features.store.get_session(&summon_session_id("T_TEST", "C_TEST", TS)).await.unwrap().is_none());
    assert!(home.launches().is_empty());
    let dms = home.owner_dms();
    assert_eq!(dms.len(), 1, "one owner DM reports the failed admission: {dms:?}");
    for expected in ["colleague message admission", "C_TEST", TS, COLLEAGUE, "missing_scope", "mpim:read"] {
      assert!(dms[0].contains(expected), "owner DM lacks {expected}: {}", dms[0]);
    }
  }

  #[tokio::test]
  async fn colleague_follow_message_that_is_not_admitted_arms_no_follow() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_OTHER"]]);
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;
    let event = json!({
      "type": "message",
      "channel": "C_TEST",
      "user": COLLEAGUE,
      "thread_ts": TS,
      "ts": LATER_TS,
    });

    let armed = handle_thread_message(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(armed, None);
    let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
    assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty());
  }

  #[tokio::test]
  async fn backfill_arms_a_follow_only_for_an_admitted_colleague_thread() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;
    home.features.startup.insert(Arc::new(FixedClientGate(Arc::clone(&api.client))) as Arc<dyn ColleagueGate>).unwrap();
    let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
    api.set_thread_messages(vec![json!({"ts": TS, "user": COLLEAGUE, "text": "help"})]);

    api.set_member_pages(&[&["U_OTHER"]]);
    let armed = backfill_followed_threads(&home.features, Arc::clone(&api.client)).await.unwrap();
    assert_eq!(armed, 0, "an unread colleague message that is not admitted arms nothing");
    assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty());

    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_thread_messages(vec![
      json!({"ts": TS, "user": "U_ALLOWED", "text": "status?"}),
      json!({"ts": LATER_TS, "user": COLLEAGUE, "text": "help"}),
    ]);
    let armed = backfill_followed_threads(&home.features, Arc::clone(&api.client)).await.unwrap();
    assert_eq!(armed, 1, "an admitted colleague message arms the follow");
    assert_eq!(triggers.list_triggers(&session_id).await.unwrap().len(), 1);
  }

  #[tokio::test]
  async fn backfill_sends_one_owner_dm_when_the_colleague_gate_read_fails() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;
    home
      .features
      .store
      .append_chat_event(&session_id, json!({"type": "agent_message", "slack": {"sender_user_id": COLLEAGUE}}))
      .await
      .unwrap();
    home.features.startup.insert(Arc::new(FixedClientGate(Arc::clone(&api.client))) as Arc<dyn ColleagueGate>).unwrap();
    api.set_thread_messages(vec![
      json!({"ts": TS, "user": "U_ALLOWED", "text": "status?"}),
      json!({"ts": LATER_TS, "user": COLLEAGUE, "text": "help"}),
    ]);
    api.set_replies_error_on_call(2, json!({"ok": false, "error": "channel_not_found"}));

    let armed = backfill_followed_threads(&home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(armed, 0, "a failed colleague gate read does not arm a follow");
    let dms = home.owner_dms();
    assert_eq!(dms.len(), 1, "one owner DM reports the gate read failure: {dms:?}");
    for expected in ["follow wake admission", "C_TEST", TS, COLLEAGUE, "channel_not_found"] {
      assert!(dms[0].contains(expected), "owner DM lacks {expected}: {}", dms[0]);
    }
    assert!(dms[0].contains(&format!("https://charlie.synthetic.test/?session={session_id}")));
  }

  #[tokio::test]
  async fn unhandled_event_drops_with_no_side_effects() {
    for event in [
      json!({"type": "app_mention", "user": "U_OTHER", "channel": "C_TEST", "ts": TS}),
      json!({"type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "ts": TS}),
    ] {
      let home = Home::new();
      let api = FakeApi::start(&[]).await;
      assert_eq!(handle_app_mention(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap(), None);
      assert!(api.calls().is_empty());
      assert!(home.features.store.get_session(&summon_session_id("T_TEST", "C_TEST", TS)).await.unwrap().is_none());
    }
  }

  #[tokio::test]
  async fn remove_reaction_treats_no_reaction_as_success() {
    let api = FakeApi::start(&[]).await;
    api.set_no_reaction();

    let response = api.client.remove_reaction("C_TEST", ACCEPTANCE_REACTION, TS).await.unwrap();

    assert_eq!(response, json!({"ok": false, "error": "no_reaction"}));
  }

  #[tokio::test]
  async fn eligible_thread_message_arms_the_follow_trigger() {
    let home = Home::new();
    let http = charliebot_compat::http_client::client(&charliebot_compat::http_client::Settings {
      https_proxy: None,
      no_proxy: Some("127.0.0.1,localhost".to_string()),
      cert_file: None,
    })
    .expect("the Slack test HTTP client builds");
    let client = Arc::new(SlackClient::with_client(
      http,
      "synthetic-bot".to_string(),
      "synthetic-app".to_string(),
      "http://127.0.0.1:1/api/".to_string(),
    ));
    let cases = [(TS, None, "1700000000.000200"), ("1700000000.000150", Some(TS), "1700000000.000250")];
    for (thread_ts, watermark, message_ts) in cases {
      let session_id = summon_session_id("T_TEST", "C_TEST", thread_ts);
      home.thread_session(&session_id, thread_ts).await;
      if let Some(watermark) = watermark {
        home
          .features
          .store
          .update_slot_fields(
            &session_id,
            "slack",
            Map::from_iter([("slack_watermark_ts".to_string(), json!(watermark))]),
          )
          .await
          .unwrap()
          .expect("the Slack session remains present");
      }
      let event = json!({
        "type": "message",
        "channel": "C_TEST",
        "user": "U_ALLOWED",
        "thread_ts": thread_ts,
        "ts": message_ts,
      });

      let armed = handle_thread_message(&event, Some(TEAM), &home.features, Arc::clone(&client)).await.unwrap();

      assert_eq!(armed.as_deref(), Some(session_id.as_str()));
      let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
      let records = triggers.list_triggers(&session_id).await.unwrap();
      assert_eq!(records.len(), 1);
      assert_eq!(records[0].message, format!("slack-thread-follow floor={message_ts}"));
    }
  }

  /// A fixed timestamp far enough back that a `ttl` session with it as its only activity is due at once.
  fn long_ago() -> charliebot_store::metadata::UtcDateTime {
    charliebot_store::metadata::UtcDateTime::parse("2020-01-01T00:00:00Z").expect("the fixed timestamp parses")
  }

  #[tokio::test]
  async fn a_ttl_archived_thread_skips_an_unmentioned_follow_up_and_an_at_reopens_it_with_the_follow_up() {
    const FOLLOW_TS: &str = "1700000000.000200";
    const MENTION_TS: &str = "1700000000.000300";
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;
    home
      .features
      .store
      .update_slot_fields(&session_id, "slack", Map::from_iter([("slack_watermark_ts".to_string(), json!(TS))]))
      .await
      .unwrap()
      .expect("the Slack session remains present");
    session_archive::write_fields(&home.features.store, &session_id, "ttl", Some(long_ago())).await.unwrap();
    assert_eq!(session_archive::scan_once(&home.features).await.unwrap(), 1);
    assert_eq!(home.features.store.task_state(&session_id).unwrap(), "archived");

    let follow = json!({
      "type": "message", "channel": "C_TEST", "user": "U_ALLOWED", "thread_ts": TS, "ts": FOLLOW_TS,
      "text": "follow-up without a mention",
    });
    let armed = handle_thread_message(&follow, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();
    assert_eq!(armed, None);
    let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
    assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty());

    api.set_thread_messages(vec![
      json!({"type": "message", "user": "U_ALLOWED", "ts": TS, "text": "first question"}),
      json!({"type": "message", "user": "U_ALLOWED", "ts": FOLLOW_TS, "text": "follow-up without a mention"}),
      json!({"type": "message", "user": "U_ALLOWED", "ts": MENTION_TS, "text": "please answer"}),
    ]);
    let mention = json!({
      "type": "app_mention", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": MENTION_TS,
    });
    let accepted = handle_app_mention(&mention, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(accepted.as_deref(), Some(session_id.as_str()));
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

  #[tokio::test]
  async fn read_eligible_over_the_real_client_keeps_only_allowed_human_messages() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_thread_messages(vec![
      json!({"type": "message", "user": "U_ALLOWED", "ts": "1700000000.000200", "text": "hi"}),
      json!({"type": "message", "subtype": "bot_message", "bot_id": "B_TEST", "ts": "1700000000.000300", "text": "bot"}),
      json!({"type": "message", "user": "U_OTHER", "ts": "1700000000.000400", "text": "lurker"}),
    ]);
    let adapter = SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client));
    let config = home.features.config.get().unwrap();
    let origin = json!({"team_id": "T_TEST", "channel_id": "C_TEST", "thread_ts": TS});
    let messages = adapter.read_eligible(&origin, &config).await.unwrap();

    assert_eq!(
      messages,
      [ThreadMessage {
        id: "1700000000.000200".to_string(),
        user: Some("U_ALLOWED".to_string()),
        text: "hi".to_string(),
        created_at: None,
        metadata: None,
        bot_id: None,
        eligible: true,
      }]
    );
    let call = api.calls().into_iter().find(|call| call.1 == "/api/conversations.replies").unwrap();
    assert_eq!(call.0, "GET");
    assert_eq!(call.2, json!({"channel": "C_TEST", "ts": TS, "include_all_metadata": "true", "limit": "100"}));
  }

  #[tokio::test]
  async fn watermark_persists_through_metadata_json() {
    let home = Home::new();
    let session = home.thread_session("synthetic-watermark-session", TS).await;
    home
      .features
      .store
      .update_slot_fields(
        &session.id,
        "slack",
        Map::from_iter([("slack_watermark_ts".to_string(), json!("1700000000.000050"))]),
      )
      .await
      .unwrap()
      .expect("the Slack session remains present");

    let reloaded = home.features.store.get_session(&session.id).await.unwrap().unwrap();
    assert_eq!(reloaded.extra.get("slack_watermark_ts"), Some(&json!("1700000000.000050")));
  }

  #[tokio::test]
  async fn thread_message_guard_chain_drops() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;
    home
      .features
      .store
      .update_slot_fields(&session_id, "slack", Map::from_iter([("slack_watermark_ts".to_string(), json!(TS))]))
      .await
      .unwrap()
      .expect("the Slack session remains present");
    for event in [
      json!({"type": "message", "subtype": "message_changed", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000200"}),
      json!({"type": "message", "subtype": "message_deleted", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000200"}),
      json!({"type": "message", "bot_id": "B_TEST", "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000200"}),
      json!({"type": "message", "user": "U_OTHER", "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000200"}),
      json!({"type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": TS}),
      json!({"type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000040"}),
    ] {
      assert_eq!(
        handle_thread_message(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap(),
        None
      );
    }
    let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
    assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty());
    assert!(api.calls().is_empty());
  }

  #[tokio::test]
  async fn reply_gate_refuses_the_stale_thread_and_persists_nothing() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let session = home.thread_session("synthetic-stale-session", TS).await;
    home
      .features
      .store
      .update_slot_fields(
        &session.id,
        "slack",
        Map::from_iter([("slack_watermark_ts".to_string(), json!("1700000000.000050"))]),
      )
      .await
      .unwrap()
      .expect("the Slack session remains present");
    api.set_thread_messages(vec![
      json!({"user": "U_ALLOWED", "ts": "1700000000.000050", "text": "the summon itself"}),
      json!({"user": "U_ALLOWED", "ts": "1700000000.000110", "text": "new follow up"}),
    ]);
    let events_before = home.features.store.load_chat_events_sync(&session.id).unwrap();

    let adapter: Arc<dyn ThreadAdapter> =
      Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
    let error = thread_entry::assert_thread_fresh(&adapter, &home.features, &session.id).await.unwrap_err();

    assert_eq!(error.status, StatusCode::PRECONDITION_FAILED);
    let ThreadDetail::Structured(detail) = error.detail else { panic!("stale thread has a structured refusal") };
    assert_eq!(detail["error"], "stale_thread");
    assert_eq!(detail["watermark_ts"], "1700000000.000050");
    assert_eq!(detail["new_messages"][0]["ts"], "1700000000.000110");
    assert!(api.posts().is_empty());
    assert_eq!(home.features.store.load_chat_events_sync(&session.id).unwrap(), events_before);
  }

  #[tokio::test]
  async fn envelope_team_id_admits_a_mention_whose_inner_event_has_no_team() {
    let home = Home::new();
    let frame = concat!(
      r#"{"type":"events_api","envelope_id":"env-1","payload":{"team_id":"T_TEST","event":"#,
      r#"{"type":"app_mention","user":"U_ALLOWED","channel":"C_TEST","ts":"1700000000.000100","text":"hi"}}}"#,
    );
    let api = FakeApi::start(&[SocketPlan::Deliver(frame)]).await;
    let task = tokio::spawn(run_listener_loop_with_initial_backoff(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
      ws_client::Settings::default(),
      Duration::ZERO,
    ));
    let expected_id = summon_session_id("T_TEST", "C_TEST", TS);
    wait_until(|| home.launches().len() == 1).await;

    let metadata = home.features.store.get_session(&expected_id).await.unwrap().unwrap();
    let origin = crate::metadata::slack_origin(&metadata).unwrap().unwrap();
    assert_eq!(
      (origin.team_id.as_str(), origin.channel_id.as_str(), origin.thread_ts.as_str()),
      ("T_TEST", "C_TEST", TS)
    );
    assert!(home.owner_dms().is_empty());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
  }

  #[tokio::test]
  async fn a_listed_mention_without_an_envelope_team_sends_one_owner_dm_and_starts_no_summon() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;

    let error = handle_app_mention(&mention(), None, &home.features, Arc::clone(&api.client)).await.unwrap_err();
    assert_eq!(error.to_string(), "Slack event envelope has no team_id");
    let dms = home.owner_dms();
    assert_eq!(dms.len(), 1, "{dms:?}");
    for expected in ["app_mention handler", "C_TEST", TS, "U_ALLOWED", "Slack event envelope has no team_id"] {
      assert!(dms[0].contains(expected), "{}", dms[0]);
    }
    assert!(home.launches().is_empty());
  }

  #[tokio::test]
  async fn a_colleague_mention_without_an_envelope_team_sends_one_owner_dm() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;

    let result = handle_app_mention(&colleague_mention(), None, &home.features, Arc::clone(&api.client)).await;
    assert!(result.is_err());
    let dms = home.owner_dms();
    assert_eq!(dms.len(), 1, "{dms:?}");
    assert!(dms[0].contains("app_mention handler") && dms[0].contains(COLLEAGUE), "{}", dms[0]);
  }

  #[tokio::test]
  async fn a_listed_thread_message_without_an_envelope_team_sends_one_owner_dm() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let event =
      json!({"type": "message", "user": "U_ALLOWED", "channel": "C_TEST", "thread_ts": TS, "ts": "1700000000.000200"});

    let result = handle_thread_message(&event, None, &home.features, Arc::clone(&api.client)).await;
    assert!(result.is_err());
    let dms = home.owner_dms();
    assert_eq!(dms.len(), 1, "{dms:?}");
    for expected in ["thread message handler", "C_TEST", TS, "U_ALLOWED", "Slack event envelope has no team_id"] {
      assert!(dms[0].contains(expected), "{}", dms[0]);
    }
  }

  #[tokio::test]
  async fn an_unlisted_mention_without_an_envelope_team_is_dropped_without_a_dm() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    let event = json!({"type": "app_mention", "user": "U_STRANGER", "channel": "C_TEST", "ts": TS});

    assert_eq!(handle_app_mention(&event, None, &home.features, Arc::clone(&api.client)).await.unwrap(), None);
    assert!(home.owner_dms().is_empty());
  }

  #[tokio::test]
  async fn listener_cancel_skips_the_close_wait() {
    let home = Home::new();
    let api = FakeApi::start(&[SocketPlan::Hold]).await;
    let task = tokio::spawn(run_listener_loop(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
      ws_client::Settings::default(),
    ));
    api.wait_for_sockets(1).await;

    let started = Instant::now();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(started.elapsed() < CLOSE_TIMEOUT, "cancel took {:?}", started.elapsed());
  }

  #[tokio::test]
  async fn listener_reconnects_within_three_seconds_after_disconnect() {
    let home = Home::new();
    let api = FakeApi::start(&[SocketPlan::Disconnect, SocketPlan::Hold]).await;
    let task = tokio::spawn(run_listener_loop_with_initial_backoff(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
      ws_client::Settings::default(),
      Duration::ZERO,
    ));
    api.wait_for_sockets(2).await;
    let times = api.socket_times();

    assert!(times[1].duration_since(times[0]) < Duration::from_secs(3));
    assert_eq!(api.open_calls(), 2);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
  }

  #[tokio::test]
  async fn listener_reconnects_after_a_dropped_connection() {
    let home = Home::new();
    let api = FakeApi::start(&[SocketPlan::Drop, SocketPlan::Hold]).await;
    let task = tokio::spawn(run_listener_loop_with_initial_backoff(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
      ws_client::Settings::default(),
      Duration::ZERO,
    ));
    api.wait_for_sockets(2).await;
    assert_eq!(api.open_calls(), 2);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
  }

  #[tokio::test]
  async fn listener_retries_a_failed_apps_connections_open() {
    let home = Home::new();
    let api = FakeApi::start(&[SocketPlan::Hold]).await;
    api.set_open_failures(1);
    let started = Instant::now();
    let task = tokio::spawn(run_listener_loop_with_initial_backoff(
      Arc::clone(&home.features),
      Arc::clone(&api.client),
      ws_client::Settings::default(),
      Duration::ZERO,
    ));
    api.wait_for_sockets(1).await;

    assert_eq!(api.open_calls(), 2);
    assert!(started.elapsed() < Duration::from_secs(3));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
  }

  #[test]
  fn the_slack_platform_name_is_a_thread_platform_key() {
    // The platform name is a thread-platform key.
    assert!(charliebot_core::event_types::THREAD_PLATFORM_KEYS.contains(&SLACK.name));
  }
}
