//! The Slack colleague admission. `colleague_admitted` decides whether one colleague message may become agent input, and
//! the wake gate applies that check to a follow-timer wake. The turn rule that makes a run read-only is the session
//! listener's (`crate::listener::turn`), for every platform.

use std::fmt::Display;
use std::sync::Arc;

use crate::listener::arrival;
use crate::thread_entry::ThreadEventData;
use anyhow::{Context, Result};
use charliebot_compat::session_links::session_page_path;
use charliebot_registry::FeatureContext;
use charliebot_registry::colleague_gate::WakeGate;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::platforms::slack::config::{NAME, SlackConfig};
use crate::platforms::slack::metadata::STORED_THREAD_TS;
use crate::platforms::slack::slack_client::{CHANNEL, SlackClient, TEXT, THREAD_TS, USER};
use crate::platforms::slack::thread_contract::SLACK;

const MESSAGE_ADMISSION_CHECK: &str = "colleague message admission";
const FOLLOW_WAKE_CHECK: &str = "follow wake admission";

/// Whether `message` is a human message from one of `ids`. A plain message, a reply with a file (`file_share`) and a
/// reply also sent to the channel (`thread_broadcast`) count; every other subtype and every bot message does not.
pub(crate) fn sent_by(message: &Value, ids: &[String]) -> bool {
  message.get("subtype").is_none_or(|subtype| subtype.is_null() || subtype.as_str().is_some_and(is_reply_subtype))
    && message.get("bot_id").is_none_or(Value::is_null)
    && message.get(USER).and_then(Value::as_str).is_some_and(|user| ids.iter().any(|id| id == user))
}

/// Whether a message subtype is one that a human reply in a thread carries.
fn is_reply_subtype(subtype: &str) -> bool {
  matches!(subtype, "file_share" | "thread_broadcast")
}

/// The admission check: whether a colleague message in `channel`'s thread `thread_ts` may become agent input. The sender
/// must be listed; an operator must be a member of the channel, read page by page; and the thread must hold an
/// operator message or a message that mentions an operator. A failed Slack read logs an error and drops the message.
pub(crate) async fn colleague_admitted(
  features: &FeatureContext,
  client: &SlackClient,
  config: &SlackConfig,
  channel: &str,
  thread_ts: &str,
  sender: &str,
  session_id: Option<&str>,
) -> bool {
  if !config.colleague_user_ids.iter().any(|id| id == sender) {
    return false;
  }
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
      notify_read_failure(features, MESSAGE_ADMISSION_CHECK, channel, thread_ts, Some(sender), session_id, &error)
        .await;
      false
    }
  }
}

async fn admission_reads(client: &SlackClient, config: &SlackConfig, channel: &str, thread_ts: &str) -> Result<bool> {
  if !client.channel_has_member(channel, &config.allowed_user_ids).await? {
    return Ok(false);
  }
  let messages = client.get_thread_replies(channel, thread_ts).await?;
  Ok(messages.iter().any(|message| speaks_to_operator(message, &config.allowed_user_ids)))
}

/// Whether `message` is from an operator or mentions one by `<@id>`.
fn speaks_to_operator(message: &Value, operators: &[String]) -> bool {
  let from_operator =
    message.get(USER).and_then(Value::as_str).is_some_and(|user| operators.iter().any(|id| id == user));
  let text = message.get(TEXT).and_then(Value::as_str).unwrap_or_default();
  from_operator || operators.iter().any(|id| text.contains(&format!("<@{id}>")))
}

/// The channel and thread timestamp of a Slack thread origin.
fn thread_of(origin: &Value) -> Result<(&str, &str)> {
  let channel = origin.get("channel_id").and_then(Value::as_str).context("the Slack origin has no channel_id")?;
  let thread_ts = origin.get(STORED_THREAD_TS).and_then(Value::as_str).context("the Slack origin has no thread_ts")?;
  Ok((channel, thread_ts))
}

fn colleague_sender<'a>(event: &'a Value, colleagues: &[String]) -> Option<&'a str> {
  let sender = event.get(SLACK.name)?.get(arrival::SENDER_USER_ID)?.as_str()?;
  colleagues.iter().any(|id| id == sender).then_some(sender)
}

fn latest_colleague_sender(events: &[Value], colleagues: &[String]) -> Option<String> {
  events.iter().rev().find_map(|event| colleague_sender(event, colleagues).map(str::to_string))
}

fn session_colleague_sender(features: &FeatureContext, session_id: &str, colleagues: &[String]) -> Option<String> {
  match features.store.load_all_facts_view_sync(session_id) {
    Ok(events) => {
      let events = events.iter().map(|event| event.event_value()).collect::<Vec<_>>();
      latest_colleague_sender(&events, colleagues)
    }
    Err(error) => {
      tracing::warn!(
        event = "slack_colleague_sender_lookup_failed",
        session = session_id,
        error = %error,
      );
      None
    }
  }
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
  config
    .server
    .public_url
    .as_deref()
    .map(|public_url| format!("{}{}", public_url.trim_end_matches('/'), session_page_path(session_id)))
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

  let sent = match features.registry.owner_dm_sender() {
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

/// Whether a follow wake of `session_id` may start a run: the first unread colleague message above the read point must
/// pass the admission check. A wake without an unread colleague message passes.
async fn follow_wake_admitted(features: &FeatureContext, client: &SlackClient, session_id: &str) -> Result<bool> {
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(true);
  };
  let Some(origin) = meta.extra(SLACK.origin_field).filter(|origin| !origin.is_null()) else {
    return Ok(true);
  };
  let (channel, thread_ts) = thread_of(origin)?;
  let config = features.config.get().context("load config")?;
  let slack = config.section::<SlackConfig>(NAME);
  let read_point = arrival::read_point(features, &SLACK, origin)?;
  let read_point = read_point.as_deref();
  let colleague_user_id = session_colleague_sender(features, session_id, &slack.colleague_user_ids);
  let messages = match client.get_thread_replies(channel, thread_ts).await {
    Ok(messages) => messages,
    Err(error) => {
      notify_read_failure(
        features,
        FOLLOW_WAKE_CHECK,
        channel,
        thread_ts,
        colleague_user_id.as_deref(),
        Some(session_id),
        &error,
      )
      .await;
      return Err(error);
    }
  };
  let unread_colleague = messages.iter().find(|message| {
    sent_by(message, &slack.colleague_user_ids)
      && read_point.is_none_or(|read_point| {
        SLACK.id_key.key(message.get("ts").and_then(Value::as_str).unwrap_or_default()) > SLACK.id_key.key(read_point)
      })
  });
  let Some(colleague) = unread_colleague else {
    return Ok(true);
  };
  let sender = colleague.get(USER).and_then(Value::as_str).context("the colleague message has no user")?;
  Ok(colleague_admitted(features, client, slack, channel, thread_ts, sender, Some(session_id)).await)
}

/// The Slack wake gate, registered in startup state by `gate_step`. Each check reads Slack with a client built from the
/// current credentials.
pub(crate) struct SlackWakeGate;

impl WakeGate for SlackWakeGate {
  fn admits_wake<'a>(
    &'a self,
    features: &'a FeatureContext,
    session_id: &'a str,
    label: &'a str,
  ) -> BoxFuture<'a, bool> {
    Box::pin(async move {
      if !label.starts_with(SLACK.follow_trigger_prefix) {
        return true;
      }
      match SlackClient::from_features(features) {
        Ok(client) => admit_follow_wake_with(features, &client, session_id).await,
        Err(error) => {
          tracing::error!(event = "slack_colleague_client_failed", error = %format!("{error:#}"));
          false
        }
      }
    })
  }
}

/// Whether a follow wake of `session_id` may start a run. A failed read drops the wake and logs an error.
pub(crate) async fn admit_follow_wake_with(features: &FeatureContext, client: &SlackClient, session_id: &str) -> bool {
  match follow_wake_admitted(features, client, session_id).await {
    Ok(admitted) => admitted,
    Err(error) => {
      tracing::error!(
        event = "slack_colleague_wake_check_failed",
        session = session_id,
        error = %format!("{error:#}"),
      );
      false
    }
  }
}

/// The startup step that registers the Slack wake gate.
pub(crate) fn gate_step(features: Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    let gate: Arc<dyn WakeGate> = Arc::new(SlackWakeGate);
    features.startup.insert(gate)?;
    Ok(())
  })
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_registry::colleague_gate::WakeGate;
  use charliebot_store::trigger_files::TriggerStatus;
  use charliebot_triggers::triggers::TriggerManager;
  use serde_json::{Value, json};
  use tokio::net::TcpListener;

  use super::*;
  use crate::platforms::slack::test_support::{FakeApi, FixedClientWakeGate, Home};

  const CHANNEL: &str = "C_TEST";
  const THREAD: &str = "1700000000.000100";

  fn config() -> SlackConfig {
    SlackConfig { allowed_user_ids: vec!["U_ALLOWED".to_string()], colleague_user_ids: vec!["U_COLLEAGUE".to_string()] }
  }

  fn message(ts: &str, user: &str, text: &str) -> Value {
    json!({"ts": ts, "user": user, "text": text})
  }

  async fn admitted(home: &Home, api: &FakeApi, sender: &str, thread_ts: &str, session_id: Option<&str>) -> bool {
    colleague_admitted(&home.features, &api.client, &config(), CHANNEL, thread_ts, sender, session_id).await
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
      &["colleague message admission", CHANNEL, THREAD, "U_COLLEAGUE", "missing_scope", "mpim:read"],
    );
    assert!(!dm.contains("synthetic-bot") && !dm.contains("synthetic-app"));
  }

  #[tokio::test]
  async fn an_unreadable_multi_person_dm_thread_drops_the_message() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_replies_unreadable();

    assert!(!colleague_admitted(&home.features, &api.client, &config(), "G_TEST", THREAD, "U_COLLEAGUE", None).await);
    assert_one_owner_dm(&home, &["colleague message admission", "G_TEST", THREAD, "U_COLLEAGUE", "channel_not_found"]);
  }

  #[tokio::test]
  async fn a_connection_failure_sends_one_owner_dm_and_drops_summon_admission() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("the synthetic listener binds");
    let address = listener.local_addr().expect("the synthetic listener has an address");
    let server = tokio::spawn(async move {
      let (connection, _) = listener.accept().await.expect("the synthetic request connects");
      drop(connection);
    });
    let http = charliebot_compat::http_client::client(&charliebot_compat::http_client::Settings {
      https_proxy: None,
      no_proxy: Some("127.0.0.1,localhost".to_string()),
      cert_file: None,
    })
    .expect("the Slack test HTTP client builds");
    let client = SlackClient::with_client(
      http,
      "synthetic-bot".to_string(),
      "synthetic-app".to_string(),
      format!("http://{address}/api/"),
    );
    let home = Home::new();

    assert!(!colleague_admitted(&home.features, &client, &config(), CHANNEL, THREAD, "U_COLLEAGUE", None).await);
    server.await.expect("the synthetic request was accepted");
    let dm = assert_one_owner_dm(&home, &["colleague message admission", CHANNEL, THREAD, "U_COLLEAGUE"]);
    let error = dm.split_once("Slack error: ").expect("the DM includes the Slack error").1;
    assert!(!error.trim().is_empty());
    assert!(!dm.contains("synthetic-bot") && !dm.contains("synthetic-app"));
  }

  #[tokio::test]
  async fn an_unlisted_sender_is_dropped_without_a_slack_read() {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_thread_messages(vec![message(THREAD, "U_ALLOWED", "status?")]);
    assert!(!admitted(&home, &api, "U_STRANGER", THREAD, None).await);
    assert!(api.calls().is_empty(), "no Slack read happens for an unlisted sender");
    assert!(home.owner_dms().is_empty());
  }

  async fn thread_home(api: &FakeApi, messages: Vec<Value>) -> (Home, String) {
    let home = Home::new();
    let session_id = crate::platforms::slack::slack_listener::summon_session_id("T_TEST", CHANNEL, THREAD);
    home.thread_session(&session_id, THREAD).await;
    home
      .features
      .store
      .append_chat_event(
        &session_id,
        json!({"id": "evt-colleague-source", "type": "agent_message", "slack": {"sender_user_id": "U_COLLEAGUE"}}),
      )
      .await
      .expect("the colleague summon appends");
    api.set_thread_messages(messages);
    home.features.startup.insert(Arc::new(FixedClientWakeGate(Arc::clone(&api.client))) as Arc<dyn WakeGate>).unwrap();
    (home, session_id)
  }

  #[tokio::test]
  async fn a_follow_wake_drops_an_unread_colleague_message_that_is_not_admitted() {
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_OTHER"]]);
    let (home, session_id) = thread_home(&api, vec![message(THREAD, "U_COLLEAGUE", "help")]).await;
    let label = "slack-thread-follow";
    assert!(
      !home.features.startup.get::<Arc<dyn WakeGate>>().unwrap().admits_wake(&home.features, &session_id, label).await
    );
  }

  #[tokio::test]
  async fn a_follow_wake_passes_when_the_unread_colleague_message_is_admitted() {
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    let (home, session_id) = thread_home(
      &api,
      vec![message(THREAD, "U_ALLOWED", "status?"), message("1700000000.000200", "U_COLLEAGUE", "why?")],
    )
    .await;
    let label = "slack-thread-follow";
    assert!(
      home.features.startup.get::<Arc<dyn WakeGate>>().unwrap().admits_wake(&home.features, &session_id, label).await
    );
    assert!(home.owner_dms().is_empty());
  }

  #[tokio::test]
  async fn a_failed_follow_wake_sends_one_owner_dm_and_still_drops_the_wake() {
    let api = FakeApi::start(&[]).await;
    let (home, session_id) = thread_home(&api, vec![message(THREAD, "U_COLLEAGUE", "help")]).await;
    api.set_replies_unreadable();
    let label = "slack-thread-follow";

    let admitted =
      home.features.startup.get::<Arc<dyn WakeGate>>().unwrap().admits_wake(&home.features, &session_id, label).await;

    assert!(!admitted);
    assert_one_owner_dm(
      &home,
      &[
        "follow wake admission",
        CHANNEL,
        THREAD,
        "U_COLLEAGUE",
        "channel_not_found",
        &format!("https://charlie.synthetic.test/?session={session_id}"),
      ],
    );
  }

  #[tokio::test]
  async fn a_failed_follow_timer_read_sends_one_dm_and_cancels_before_dispatch() {
    let api = FakeApi::start(&[]).await;
    let (home, session_id) = thread_home(&api, vec![message(THREAD, "U_COLLEAGUE", "help")]).await;
    api.set_replies_unreadable();
    let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
    let label = "slack-thread-follow";
    let trigger = triggers
      .create_trigger(&session_id, 0, label, None, None, None, false)
      .await
      .expect("the synthetic follow timer is created");

    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
      loop {
        let current = triggers
          .list_triggers(&session_id)
          .await
          .expect("the follow timer can be read")
          .into_iter()
          .find(|current| current.id == trigger.id)
          .expect("the follow timer remains recorded");
        if current.status == TriggerStatus::Cancelled {
          break current;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
      }
    })
    .await
    .expect("the failed colleague gate cancels the due timer");

    assert_eq!(cancelled.fire_reason.as_deref(), Some("colleague message not admitted"));
    assert!(home.launches().is_empty(), "a refused timer starts no run");
    assert_one_owner_dm(
      &home,
      &[
        "follow wake admission",
        CHANNEL,
        THREAD,
        "U_COLLEAGUE",
        "channel_not_found",
        &format!("https://charlie.synthetic.test/?session={session_id}"),
      ],
    );
  }

  #[tokio::test]
  async fn a_follow_wake_rechecks_membership_after_the_operator_leaves() {
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    let (home, session_id) = thread_home(
      &api,
      vec![message(THREAD, "U_ALLOWED", "status?"), message("1700000000.000200", "U_COLLEAGUE", "why?")],
    )
    .await;
    let label = "slack-thread-follow";
    let gate = home.features.startup.get::<Arc<dyn WakeGate>>().unwrap();
    assert!(gate.admits_wake(&home.features, &session_id, label).await);

    api.set_member_pages(&[&["U_OTHER"]]);
    assert!(!gate.admits_wake(&home.features, &session_id, label).await);
  }
}
