//! The Slack summon admission for a thread that no listener holds. `colleague_admitted` decides whether a human's `@`
//! summon may start a session: the operator must be a member of the channel, and the thread must hold an operator
//! message or a message that mentions an operator.

use std::fmt::Display;

use anyhow::Result;
use charliebot_compat::session_links::session_page_path;
use charliebot_services::FeatureContext;
use serde_json::Value;

use crate::platforms::slack::config::SlackConfig;
use crate::platforms::slack::slack_client::{CHANNEL, SlackClient, TEXT, THREAD_TS, USER};

const MESSAGE_ADMISSION_CHECK: &str = "colleague message admission";

/// The admission check: whether a human `@` summon from `sender` in `channel`'s thread `thread_ts` may start a session. An
/// operator must be a member of the channel, read page by page, and the thread must hold an operator message or a message
/// that mentions an operator. A failed Slack read logs an error, notifies the owner, and drops the summon.
pub(crate) async fn colleague_admitted(
  features: &FeatureContext,
  client: &SlackClient,
  config: &SlackConfig,
  channel: &str,
  thread_ts: &str,
  sender: &str,
  session_id: Option<&str>,
) -> bool {
  match admission_reads(client, config, channel, thread_ts).await {
    Ok(true) => true,
    Ok(false) => {
      tracing::info!(event = "slack_colleague_message_not_admitted", channel, thread_ts, sender);
      false
    }
    Err(error) => {
      tracing::error!(
        event = "slack_colleague_admission_failed",
        channel,
        thread_ts,
        sender,
        error = %format!("{error:#}"),
      );
      notify_read_failure(
        features,
        MESSAGE_ADMISSION_CHECK,
        channel,
        thread_ts,
        Some(sender),
        session_id,
        &error,
      )
      .await;
      false
    }
  }
}

async fn admission_reads(
  client: &SlackClient,
  config: &SlackConfig,
  channel: &str,
  thread_ts: &str,
) -> Result<bool> {
  if !client.channel_has_member(channel, &config.allowed_user_ids).await? {
    return Ok(false);
  }
  let messages = client.get_thread_replies(channel, thread_ts).await?;
  Ok(messages.iter().any(|message| speaks_to_operator(message, &config.allowed_user_ids)))
}

/// Whether `message` is from an operator or mentions one by `<@id>`.
pub(crate) fn speaks_to_operator(message: &Value, operators: &[String]) -> bool {
  let from_operator = message
    .get(USER)
    .and_then(Value::as_str)
    .is_some_and(|user| operators.iter().any(|id| id == user));
  let text = message.get(TEXT).and_then(Value::as_str).unwrap_or_default();
  from_operator || operators.iter().any(|id| text.contains(&format!("<@{id}>")))
}

async fn session_link(features: &FeatureContext, session_id: &str) -> Option<String> {
  match features.store.get_session(session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return None,
    Err(error) => {
      tracing::warn!(
        event = "slack_colleague_session_link_lookup_failed",
        session = session_id,
        error = %error,
      );
      return None;
    }
  }
  let config = match features.config.get() {
    Ok(config) => config,
    Err(error) => {
      tracing::warn!(
        event = "slack_colleague_session_link_config_failed",
        session = session_id,
        error = %error,
      );
      return None;
    }
  };
  config.server.public_url.as_deref().map(|public_url| {
    format!("{}{}", public_url.trim_end_matches('/'), session_page_path(session_id))
  })
}

async fn notify_read_failure(
  features: &FeatureContext,
  check: &str,
  channel: &str,
  thread_ts: &str,
  slack_user_id: Option<&str>,
  session_id: Option<&str>,
  error: &impl Display,
) {
  let slack_user_id = slack_user_id.unwrap_or("unavailable");
  let mut text = format!(
    "CharlieBot Slack check failed: {check}\nChannel: {channel}\nThread ts: {thread_ts}\nSlack user: {slack_user_id}\n",
  );
  if let Some(session_id) = session_id
    && let Some(link) = session_link(features, session_id).await
  {
    text.push_str(&format!("Session: <{link}|Open CharlieBot session>\n"));
  }
  text.push_str(&format!("Slack error: {error:#}"));

  let sent = match features.hooks.owner_dm_sender() {
    Ok(send) => send(features, &text).await,
    Err(error) => Err(error),
  };
  match sent {
    Ok(ts) => tracing::info!(ts = %ts, check, "slack_colleague_failure_dm_sent"),
    Err(error) => tracing::warn!(error = %error, check, "slack_colleague_failure_dm_failed"),
  }
}

/// The owner DM for a summon or follow handler that failed for a listed sender. The DM names the check, the event's
/// channel and thread, the sender and the error. An event without a channel or thread ts names it as "unavailable".
pub(crate) async fn notify_handler_failure(
  features: &FeatureContext,
  check: &str,
  event: &Value,
  sender: &str,
  error: &impl Display,
) {
  let channel = event.get(CHANNEL).and_then(Value::as_str).unwrap_or("unavailable");
  let thread_ts = event
    .get(THREAD_TS)
    .and_then(Value::as_str)
    .or_else(|| event.get("ts").and_then(Value::as_str))
    .unwrap_or("unavailable");
  notify_read_failure(features, check, channel, thread_ts, Some(sender), None, error).await;
}

#[cfg(test)]
mod tests {

  use charliebot_compat::http_client::Settings;
  use serde_json::{Value, json};
  use tokio::net::TcpListener;

  use super::*;
  use crate::platforms::slack::test_support::{FakeApi, Home};

  const CHANNEL: &str = "C_TEST";
  const THREAD: &str = "1700000000.000100";

  fn config() -> SlackConfig {
    SlackConfig { allowed_user_ids: vec!["U_ALLOWED".to_string()], ..SlackConfig::default() }
  }

  fn message(ts: &str, user: &str, text: &str) -> Value {
    json!({"ts": ts, "user": user, "text": text})
  }

  async fn admitted(
    home: &Home,
    api: &FakeApi,
    sender: &str,
    thread_ts: &str,
    session_id: Option<&str>,
  ) -> bool {
    colleague_admitted(
      &home.features,
      &api.client,
      &config(),
      CHANNEL,
      thread_ts,
      sender,
      session_id,
    )
    .await
  }

  fn assert_one_owner_dm(home: &Home, expected: &[&str]) -> String {
    let messages = home.owner_dms();
    assert_eq!(messages.len(), 1, "one owner DM is sent: {messages:?}");
    let message = messages.into_iter().next().expect("the owner DM is present");
    for expected in expected {
      assert!(message.contains(expected), "owner DM lacks {expected}: {message}");
    }
    message
  }

  #[tokio::test]
  async fn colleague_message_is_admitted_when_the_operator_is_a_member_and_has_spoken() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_OTHER", "U_ALLOWED"]]);
    api.set_thread_messages(vec![
      message(THREAD, "U_ALLOWED", "status?"),
      message("1700000000.000200", "U_COLLEAGUE", "why?"),
    ]);
    assert!(admitted(&home, &api, "U_COLLEAGUE", THREAD, None).await);
    assert!(home.owner_dms().is_empty());
  }

  #[tokio::test]
  async fn a_top_level_colleague_message_that_mentions_the_operator_admits_itself() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_thread_messages(vec![message(THREAD, "U_COLLEAGUE", "<@U_ALLOWED> help")]);
    assert!(admitted(&home, &api, "U_COLLEAGUE", THREAD, None).await);
  }

  #[tokio::test]
  async fn a_top_level_colleague_message_without_a_mention_is_dropped() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_thread_messages(vec![message(THREAD, "U_COLLEAGUE", "help")]);
    assert!(!admitted(&home, &api, "U_COLLEAGUE", THREAD, None).await);
  }

  #[tokio::test]
  async fn the_operator_on_the_second_member_page_is_admitted() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_OTHER_ONE"], &["U_OTHER_TWO", "U_ALLOWED"]]);
    api.set_thread_messages(vec![message(THREAD, "U_ALLOWED", "status?")]);
    assert!(admitted(&home, &api, "U_COLLEAGUE", THREAD, None).await);
  }

  #[tokio::test]
  async fn a_channel_without_the_operator_drops_the_message_even_with_the_operator_in_the_thread() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_OTHER_ONE"], &["U_OTHER_TWO"]]);
    api.set_thread_messages(vec![message(THREAD, "U_ALLOWED", "status?")]);
    assert!(!admitted(&home, &api, "U_COLLEAGUE", THREAD, None).await);
  }

  #[tokio::test]
  async fn an_unreadable_member_list_drops_the_message() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_members_error(json!({"ok": false, "error": "missing_scope", "needed": "mpim:read"}));
    api.set_thread_messages(vec![message(THREAD, "U_ALLOWED", "status?")]);
    assert!(!admitted(&home, &api, "U_COLLEAGUE", THREAD, None).await);
    let dm = assert_one_owner_dm(
      &home,
      &[
        "colleague message admission",
        CHANNEL,
        THREAD,
        "U_COLLEAGUE",
        "missing_scope",
        "mpim:read",
      ],
    );
    assert!(!dm.contains("synthetic-bot") && !dm.contains("synthetic-app"));
  }

  #[tokio::test]
  async fn an_unreadable_multi_person_dm_thread_drops_the_message() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_replies_unreadable();

    assert!(
      !colleague_admitted(
        &home.features,
        &api.client,
        &config(),
        "G_TEST",
        THREAD,
        "U_COLLEAGUE",
        None
      )
      .await
    );
    assert_one_owner_dm(
      &home,
      &["colleague message admission", "G_TEST", THREAD, "U_COLLEAGUE", "channel_not_found"],
    );
  }

  #[tokio::test]
  async fn a_connection_failure_sends_one_owner_dm_and_drops_summon_admission() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("the synthetic listener binds");
    let address = listener.local_addr().expect("the synthetic listener has an address");
    let server = tokio::spawn(async move {
      let (connection, _) = listener.accept().await.expect("the synthetic request connects");
      drop(connection);
    });
    let http = charliebot_compat::http_client::client(&Settings {
      https_proxy: None,
      no_proxy: Some("127.0.0.1,localhost".to_string()),
      cert_file: None,
    })
    .expect("the Slack test HTTP client builds");
    let client = SlackClient::with_client(
      http,
      "synthetic-bot".to_string(),
      "synthetic-app".to_string(),
      None,
      format!("http://{address}/api/"),
    );
    let home = Home::new();

    assert!(
      !colleague_admitted(&home.features, &client, &config(), CHANNEL, THREAD, "U_COLLEAGUE", None)
        .await
    );
    server.await.expect("the synthetic request was accepted");
    let dm =
      assert_one_owner_dm(&home, &["colleague message admission", CHANNEL, THREAD, "U_COLLEAGUE"]);
    let error = dm.split_once("Slack error: ").expect("the DM includes the Slack error").1;
    assert!(!error.trim().is_empty());
    assert!(!dm.contains("synthetic-bot") && !dm.contains("synthetic-app"));
  }
}
