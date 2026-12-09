//! The reply shapes that reach the followed-thread handling: a plain reply, a reply with a file (`file_share`) and a
//! reply also sent to the channel (`thread_broadcast`).

use std::sync::Arc;

use crate::thread_entry::ThreadAdapter;
use charliebot_core::test_support::LogCapture;
use charliebot_triggers::triggers::TriggerManager;
use serde_json::{Value, json};

use crate::platforms::slack::listener_intake::handle_message;
use crate::platforms::slack::slack_listener::summon_session_id;
use crate::platforms::slack::test_support::{FakeApi, Home};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;

const TS: &str = "1700000000.000100";
/// The workspace id of a thread message, carried by the envelope's top-level `team_id`.
const TEAM: &str = "T_TEST";
const COLLEAGUE: &str = "U_COLLEAGUE";
const LATER_TS: &str = "1700000000.000200";

/// A message event in the followed thread `TS` from `user`, with the subtype Slack puts on it when there is one.
fn thread_event(subtype: Option<&str>, user: &str, ts: &str) -> Value {
  let mut event = json!({"type": "message", "channel": "C_TEST", "user": user, "thread_ts": TS, "ts": ts});
  if let Some(subtype) = subtype {
    event["subtype"] = json!(subtype);
  }
  event
}

/// The reply shapes that reach the thread handling as a plain reply does: no subtype, a file reply and a reply also
/// sent to the channel.
const REPLY_SHAPES: [Option<&str>; 3] = [None, Some("file_share"), Some("thread_broadcast")];

#[tokio::test]
async fn operator_reply_shapes_arm_the_follow_like_a_plain_reply() {
  for subtype in REPLY_SHAPES {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    // The follow reads the thread above its read point, so the reply is in the thread.
    api.set_thread_messages(vec![json!({"user": "U_ALLOWED", "ts": LATER_TS, "text": "follow up"})]);
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;

    let event = thread_event(subtype, "U_ALLOWED", LATER_TS);
    let armed = handle_message(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(armed.as_deref(), Some(session_id.as_str()), "reply shape {subtype:?}");
    let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
    let records = triggers.list_triggers(&session_id).await.unwrap();
    assert_eq!(records.len(), 1, "reply shape {subtype:?}");
    assert_eq!(records[0].message, "slack-thread-follow");
  }
}

#[tokio::test]
async fn colleague_reply_shapes_run_the_admission_gate_and_arm_when_admitted() {
  for subtype in REPLY_SHAPES {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_ALLOWED"]]);
    api.set_thread_messages(vec![json!({"ts": TS, "user": "U_ALLOWED", "text": "status?"})]);
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;

    let event = thread_event(subtype, COLLEAGUE, LATER_TS);
    let armed = handle_message(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(armed.as_deref(), Some(session_id.as_str()), "reply shape {subtype:?}");
    assert!(
      api.calls().iter().any(|call| call.1 == "/api/conversations.members"),
      "the admission gate reads the channel for reply shape {subtype:?}"
    );
  }
}

#[tokio::test]
async fn colleague_reply_shapes_run_the_admission_gate_and_log_a_refusal() {
  for subtype in REPLY_SHAPES {
    let home = Home::new();
    let api = FakeApi::start(&[]).await;
    api.set_member_pages(&[&["U_OTHER"]]);
    api.set_thread_messages(vec![json!({"ts": TS, "user": "U_ALLOWED", "text": "status?"})]);
    let session_id = summon_session_id("T_TEST", "C_TEST", TS);
    home.thread_session(&session_id, TS).await;
    let log = LogCapture::default();
    let _capture = log.install();

    let event = thread_event(subtype, COLLEAGUE, LATER_TS);
    let armed = handle_message(&event, Some(TEAM), &home.features, Arc::clone(&api.client)).await.unwrap();

    assert_eq!(armed, None, "reply shape {subtype:?}");
    assert!(
      log.text().contains("slack_colleague_message_not_admitted"),
      "reply shape {subtype:?} logs the refusal: {}",
      log.text()
    );
    let triggers = home.features.startup.require::<Arc<TriggerManager>>().unwrap();
    assert!(triggers.list_triggers(&session_id).await.unwrap().is_empty(), "reply shape {subtype:?}");
  }
}

#[tokio::test]
async fn read_eligible_keeps_file_and_broadcast_replies_from_humans_and_drops_bot_replies() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_thread_messages(vec![
    json!({"type": "message", "subtype": "thread_broadcast", "user": COLLEAGUE, "ts": LATER_TS, "text": "broadcast"}),
    json!({"type": "message", "subtype": "file_share", "user": "U_ALLOWED", "ts": "1700000000.000300", "text": "file"}),
    json!({"type": "message", "subtype": "thread_broadcast", "bot_id": "B_TEST", "ts": "1700000000.000400", "text": "bot"}),
  ]);
  let adapter = SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client));
  let config = home.features.config.get().unwrap();
  let origin = json!({"team_id": "T_TEST", "channel_id": "C_TEST", "thread_ts": TS});

  let messages = adapter.read_eligible(&origin, &config).await.unwrap();

  let ids: Vec<&str> = messages.iter().map(|message| message.id.as_str()).collect();
  assert_eq!(ids, [LATER_TS, "1700000000.000300"]);
}
