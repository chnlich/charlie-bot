//! Slack Socket Mode events and the Slack face of the shared thread core.

use std::sync::Arc;
use std::time::Duration;

use crate::listener::catch_up_retry::CatchUpRetry;
use crate::listener::sender_role::SenderRole;
use crate::listener_connection::{Backoff, INITIAL_BACKOFF, socket_options};
use crate::thread_entry::{self, Summon, ThreadAdapter, ThreadMessage, ThreadReplyError};
use anyhow::{Context, Result, bail};
use charliebot_compat::ws_client::{self, Message, Receiver, Sender, Settings};
use charliebot_core::event_types::SENDER_USER_ID;
use charliebot_core::text_repr::is_truthy;
use charliebot_session_api::Handles;
use serde_json::{Value, json};

use crate::platforms::slack::colleague::{colleague_admitted, notify_handler_failure};
use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::listener_intake;
use crate::platforms::slack::metadata::STORED_THREAD_TS;
pub use crate::platforms::slack::slack_client::SlackClient;
use crate::platforms::slack::slack_client::{CHANNEL, TEXT, THREAD_TS, USER, bot_marker};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
pub use crate::platforms::slack::thread_adapter::summon_session_id;
use crate::platforms::slack::thread_contract::SLACK;
use charliebot_core::event_types::BOT_ID;

const APP_MENTION_CHECK: &str = "app_mention handler";

/// The acceptance of one `app_mention`. A mention in a place that a session listens to lands in that session
/// (`listener_intake::handle_mention`). Any other mention is a summon from a human: the operator's opens or reuses the
/// thread's session, and another person's must first pass the admission check (`colleague_admitted`). `team_id` is the
/// envelope's top-level `team_id`. A failure sends the owner one DM.
pub async fn handle_app_mention(
  event: &Value,
  team_id: Option<&str>,
  handles: &Arc<Handles>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let slack_config = config.section::<SlackConfig>(NAME);
  let user = event.get(USER).and_then(Value::as_str);
  let Some(user) =
    user.filter(|_| event.get("type").and_then(Value::as_str) == Some("app_mention"))
  else {
    tracing::debug!(
      event = "slack_mention_dropped",
      channel = ?event.get(CHANNEL),
      thread_ts = ?truthy_text(event.get(THREAD_TS)),
      slack_user = ?user,
    );
    return Ok(None);
  };
  let is_operator = slack_config.allowed_user_ids.iter().any(|allowed| allowed == user);
  // The envelope's team id is read inside the result, so a failure of it reaches the owner's DM like any other.
  let result = async {
    let team = listener_intake::required_team_id(team_id)?;
    match listener_intake::handle_mention(event, team, handles, Arc::clone(&client)).await? {
      Some(session) => Ok(Some(session)),
      None => {
        accept_app_mention(event, team_id, handles, &client, slack_config, user, is_operator).await
      }
    }
  }
  .await;
  if let Err(error) = &result {
    notify_handler_failure(features, APP_MENTION_CHECK, event, user, error).await;
  }
  result
}

async fn accept_app_mention(
  event: &Value,
  team_id: Option<&str>,
  handles: &Arc<Handles>,
  client: &Arc<SlackClient>,
  slack_config: &SlackConfig,
  user: &str,
  is_operator: bool,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let channel_id = required_text(event, CHANNEL)?;
  let thread_ts = truthy_text(event.get(THREAD_TS))
    .or_else(|| truthy_text(event.get("ts")))
    .ok_or_else(|| ThreadReplyError::failure("Slack app_mention has no ts"))?;
  let mention_ts = required_text(event, "ts")?;
  let team_id = listener_intake::required_team_id(team_id)?;
  let session_id = summon_session_id(team_id, channel_id, thread_ts);
  if !is_operator
    && !colleague_admitted(
      features,
      client,
      slack_config,
      channel_id,
      thread_ts,
      user,
      Some(&session_id),
    )
    .await
  {
    return Ok(None);
  }
  let label = format!("Slack {}", client.conversation_label(channel_id).await);
  let origin = json!({"team_id": team_id, "channel_id": channel_id, (STORED_THREAD_TS): thread_ts});
  let mut block = json!({
    "channel_id": channel_id,
    (STORED_THREAD_TS): thread_ts,
    "mention_ts": mention_ts,
    (SENDER_USER_ID): user,
  });
  let app = bot_marker(event, &slack_config.allowed_user_ids);
  if let Some(app) = &app {
    block[BOT_ID] = json!(app);
  }
  let content = thread_entry::summon_content(&SLACK, event.get(TEXT).and_then(Value::as_str));
  let role = SenderRole::of(app.is_some(), is_operator);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&handles.features), Arc::clone(client)));
  let sender = adapter
    .sender_label(&ThreadMessage {
      id: mention_ts.to_string(),
      user: Some(user.to_string()),
      text: String::new(),
      created_at: None,
      metadata: None,
      bot_id: None,
      author_name: None,
    })
    .await?;
  let result = thread_entry::accept_summon(
    &adapter,
    handles,
    Summon {
      session_id: &session_id,
      label: &label,
      origin: &origin,
      block: &block,
      content: &content,
      user: Some(user),
      sender: &sender,
      role,
    },
  )
  .await?;
  Ok(Some(result))
}

/// Backfill every listened Slack place on a socket connection (`listener_intake::backfill_on_connect`).
pub async fn backfill_followed_threads(
  handles: &Arc<Handles>,
  client: Arc<SlackClient>,
  retry: &mut CatchUpRetry,
) -> Result<usize, ThreadReplyError> {
  let _features = &handles.features;
  listener_intake::backfill_on_connect(handles, client, retry).await
}

/// The report of queued Slack summons lost across a restart.
pub async fn backfill_lost_summons(handles: &Arc<Handles>) -> Result<usize, ThreadReplyError> {
  let _features = &handles.features;
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::lazy(Arc::clone(&handles.features)));
  thread_entry::backfill_lost_summons(&adapter, handles).await
}

/// The Socket Mode loop, which runs until the service cancels this task.
pub async fn run_listener(handles: Arc<Handles>) -> Result<()> {
  let _features = Arc::clone(&handles.features);
  let client = Arc::new(SlackClient::from_features(&handles.features)?);
  run_listener_loop(handles, client, Settings::from_env()).await
}

async fn run_listener_loop(
  handles: Arc<Handles>,
  client: Arc<SlackClient>,
  ws_settings: Settings,
) -> Result<()> {
  let _features = Arc::clone(&handles.features);
  run_listener_loop_with_initial_backoff(handles, client, ws_settings, INITIAL_BACKOFF).await
}

async fn run_listener_loop_with_initial_backoff(
  handles: Arc<Handles>,
  client: Arc<SlackClient>,
  ws_settings: Settings,
  initial_backoff: Duration,
) -> Result<()> {
  let _features = Arc::clone(&handles.features);
  let mut backoff = Backoff::new(initial_backoff);
  let options = socket_options();
  let mut retry = CatchUpRetry::default();
  loop {
    let url = match client.open_connection().await {
      Ok(url) => url,
      Err(error) => {
        tracing::warn!(event = "slack_listener_connect_failed", error = %error);
        backoff.wait().await;
        continue;
      }
    };
    backoff.reset();

    match ws_client::connect(&url, &options, &ws_settings).await {
      Ok((sender, receiver)) => {
        let result =
          serve_socket_mode(&sender, receiver, &handles, Arc::clone(&client), &mut retry).await;
        sender.abort();
        if let Err(error) = result {
          tracing::warn!(event = "slack_listener_connection_dropped", error = %error);
        }
      }
      Err(error) => {
        tracing::warn!(event = "slack_listener_connection_dropped", error = %error);
      }
    }

    backoff.wait().await;
  }
}

async fn serve_socket_mode(
  sender: &Sender,
  mut receiver: Receiver,
  handles: &Arc<Handles>,
  client: Arc<SlackClient>,
  retry: &mut CatchUpRetry,
) -> Result<()> {
  let _features = &handles.features;
  expect_hello(&mut receiver).await?;
  tracing::info!(event = "slack_listener_connected");
  backfill_followed_threads(handles, Arc::clone(&client), retry).await?;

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
      .then(|| {
        envelope
          .get("payload")
          .filter(|payload| is_truthy(payload))
          .and_then(|payload| payload.get("event"))
      })
      .flatten();
    let Some(inner) = inner.filter(|event| is_truthy(event)) else {
      continue;
    };
    // The workspace id of every event is the payload's top-level `team_id`: Slack documents it as the workspace the
    // event occurred in. An inner event may carry no team field, so the inner event is never read for it.
    let team_id = envelope.get("payload").and_then(|payload| truthy_text(payload.get("team_id")));
    match inner.get("type").and_then(Value::as_str) {
      Some("app_mention") => {
        let channel = inner.get(CHANNEL);
        let thread_ts = truthy_text(inner.get(THREAD_TS)).or_else(|| truthy_text(inner.get("ts")));
        let slack_user = inner.get(USER);
        match handle_app_mention(inner, team_id, handles, Arc::clone(&client)).await {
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
        if let Err(error) =
          listener_intake::handle_message(inner, team_id, handles, Arc::clone(&client)).await
        {
          tracing::error!(
            event = "slack_listener_message_handle_failed",
            channel = ?inner.get(CHANNEL),
            thread_ts = ?inner.get(THREAD_TS),
            slack_user = ?inner.get(USER),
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
    Message::Binary(bytes) => {
      serde_json::from_slice(&bytes).context("Socket Mode frame is not JSON")
    }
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

#[cfg(test)]
mod tests;
