//! The transcript places the facts a worker received between its run blocks: the user messages Chao sent and the
//! pool switches that changed the model.

use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_store::Store;
use charliebot_store::for_you;
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunOutcomeKind};
use serde_json::{Value, json};

use super::tests::{finish_run, register_run, run_record};
use super::{TranscriptEntry, load_worker_transcript};
use crate::test_support::{GatedHome, create_node, feature_context_with_config};

/// The backends of these tests: two options on different models, a second login of the first, and the pool the
/// switch events name.
const FAILOVER_CONFIG: &str = concat!(
  "backends:\n",
  "  options:\n",
  "    - {id: synthetic-a, label: Synthetic A, type: synthetic, billing: payg, model: model-a}\n",
  "    - {id: synthetic-b, label: Synthetic B, type: synthetic, billing: payg, model: model-b}\n",
  "    - {id: synthetic-a-alt, label: Synthetic A alt, type: synthetic, billing: payg, model: model-a}\n",
  "  pools:\n",
  "    - {id: synthetic-pool, label: Synthetic Pool, members: [synthetic-a, synthetic-b, synthetic-a-alt]}\n",
  "  calls:\n",
  "    new_session: synthetic-a\n",
);

async fn worker_context(label: &str) -> (GatedHome, Arc<FeatureContext>, String) {
  let (home, handles) = feature_context_with_config(FAILOVER_CONFIG);
  let features = Arc::clone(&handles.features);
  let root =
    create_node(features.store.as_ref(), &format!("{label}-manager"), None, TaskProfile::Manager)
      .await;
  let worker = create_node(
    features.store.as_ref(),
    &format!("{label}-worker"),
    Some(&root.id),
    TaskProfile::Worker,
  )
  .await;
  (home, features, worker.id)
}

fn at(stamp: &str) -> UtcDateTime {
  UtcDateTime::parse(stamp).unwrap()
}

/// A stored `quota_failover` as `persist_and_broadcast` writes it: the session's facts log holds the switch.
fn switch_event(from: &str, to: &str, timestamp: &str) -> Value {
  json!({
    "type": event_types::QUOTA_FAILOVER,
    "set": "synthetic-pool",
    "from": from,
    "to": to,
    "reason": event_types::QUOTA_REASON_QUOTA_ERROR,
    "recovers_at": "2026-10-17T10:00:00Z",
    "timestamp": timestamp,
  })
}

fn user_event(id: &str, content: &str, timestamp: &str) -> Value {
  json!({
    "type": event_types::USER,
    "id": id,
    "content": content,
    "actor": "user",
    "timestamp": timestamp,
  })
}

/// A finished first run, the gap's stored events, then a second run on `second_backend`. `finish_second` decides
/// whether the second run ended, as an ended and a running worker differ.
async fn two_run_worker(
  store: &Store,
  session_id: &str,
  second_backend: &str,
  gap_events: &[Value],
  finish_second: bool,
) {
  register_run(
    store,
    run_record("run-first", session_id, RunKind::Work, Some(at("2026-10-17T09:00:00Z"))),
  )
  .await;
  finish_run(store, session_id, "run-first", RunOutcomeKind::Success, at("2026-10-17T09:00:10Z"))
    .await;
  for event in gap_events {
    store.append_chat_event(session_id, event.clone()).await.unwrap();
  }
  let mut second =
    run_record("run-second", session_id, RunKind::Work, Some(at("2026-10-17T09:00:20Z")));
  second.backend = Some(second_backend.to_string());
  register_run(store, second).await;
  if finish_second {
    finish_run(
      store,
      session_id,
      "run-second",
      RunOutcomeKind::Success,
      at("2026-10-17T09:00:30Z"),
    )
    .await;
  }
}

fn event_types_of(entry: &TranscriptEntry) -> Vec<Value> {
  entry.events.iter().map(|event| event.to_value()["type"].clone()).collect()
}

/// The committed messages' `kind` or `role`, for order assertions across run blocks.
fn committed_marks(entry: &TranscriptEntry) -> Vec<String> {
  entry
    .projection
    .committed()
    .iter()
    .map(|message| {
      message["kind"].as_str().or_else(|| message["role"].as_str()).unwrap_or_default().to_string()
    })
    .collect()
}

fn fallback_notices(entry: &TranscriptEntry) -> Vec<Value> {
  entry
    .projection
    .committed()
    .iter()
    .filter(|message| message["role"] == event_types::MODEL_FALLBACK_NOTICE)
    .map(|message| message.as_ref().clone())
    .collect()
}

#[tokio::test]
async fn a_user_message_sits_between_the_run_blocks_it_falls_between() {
  let (_home, features, session_id) =
    worker_context(&format!("user-message-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  two_run_worker(
    store,
    &session_id,
    "synthetic-b",
    &[user_event("user-message-1", "one more change", "2026-10-17T09:00:12Z")],
    true,
  )
  .await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  assert_eq!(
    event_types_of(&entry),
    [
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
      json!(event_types::USER),
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
    ]
  );
  assert!(
    entry
      .projection
      .committed()
      .iter()
      .any(|message| message["role"] == "user" && message["content"] == "one more change"),
    "the message reaches the projection as a user message"
  );
}

/// A stored `quota_failover` between two runs lands after the first run's block and before the second run's header,
/// and the notice names both options' labels with the sentence as its content.
#[tokio::test]
async fn a_model_switch_sits_between_the_run_blocks_it_falls_between() {
  let (_home, features, session_id) =
    worker_context(&format!("model-switch-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  two_run_worker(
    store,
    &session_id,
    "synthetic-b",
    &[switch_event("synthetic-a", "synthetic-b", "2026-10-17T09:00:12Z")],
    true,
  )
  .await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  assert_eq!(
    event_types_of(&entry),
    [
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
      json!(event_types::QUOTA_FAILOVER),
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
    ]
  );

  let notices = fallback_notices(&entry);
  assert_eq!(notices.len(), 1, "the switch commits one fallback notice");
  let notice = &notices[0];
  assert_eq!(notice["configured_model"], "Synthetic A");
  assert_eq!(notice["served_models"], json!(["Synthetic B"]));
  assert!(notice["content"].as_str().unwrap().contains("switched to"));

  // The notice sits between the first run's end and the second run's header, and takes no For-you slot.
  let marks = committed_marks(&entry);
  let first_end = marks.iter().position(|mark| mark.as_str() == event_types::RUN_END).unwrap();
  let second_header =
    marks.iter().rposition(|mark| mark.as_str() == event_types::RUN_HEADER).unwrap();
  let notice_at = entry
    .projection
    .committed()
    .iter()
    .position(|message| message["role"] == event_types::MODEL_FALLBACK_NOTICE)
    .unwrap();
  assert!(first_end < notice_at && notice_at < second_header, "{marks:?}");
  assert!(!for_you::is_for_you_row(notice), "a switch takes no For-you row");
}

/// A switch between two logins of one model adds nothing to a worker's page, as the fallback rule decides.
#[tokio::test]
async fn a_switch_between_logins_of_one_model_adds_nothing() {
  let (_home, features, session_id) =
    worker_context(&format!("same-model-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  two_run_worker(
    store,
    &session_id,
    "synthetic-a-alt",
    &[switch_event("synthetic-a", "synthetic-a-alt", "2026-10-17T09:00:12Z")],
    true,
  )
  .await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  assert_eq!(
    event_types_of(&entry),
    [
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
    ]
  );
  assert!(fallback_notices(&entry).is_empty());
}

/// A switch to or from an option the config does not hold adds nothing either.
#[tokio::test]
async fn a_switch_to_an_unconfigured_option_adds_nothing() {
  let (_home, features, session_id) =
    worker_context(&format!("unconfigured-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  two_run_worker(
    store,
    &session_id,
    "synthetic-b",
    &[switch_event("synthetic-a", "ghost-option", "2026-10-17T09:00:12Z")],
    true,
  )
  .await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  assert_eq!(
    event_types_of(&entry),
    [
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
    ]
  );
  assert!(fallback_notices(&entry).is_empty());
}

/// A user message and a switch in the same gap keep their send order between the run blocks.
#[tokio::test]
async fn a_user_message_and_a_switch_in_one_gap_keep_send_order() {
  let (_home, features, session_id) =
    worker_context(&format!("mixed-gap-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  two_run_worker(
    store,
    &session_id,
    "synthetic-b",
    &[
      user_event("user-message-1", "first note", "2026-10-17T09:00:11Z"),
      switch_event("synthetic-a", "synthetic-b", "2026-10-17T09:00:13Z"),
      user_event("user-message-2", "second note", "2026-10-17T09:00:15Z"),
    ],
    true,
  )
  .await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  assert_eq!(
    event_types_of(&entry),
    [
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
      json!(event_types::USER),
      json!(event_types::QUOTA_FAILOVER),
      json!(event_types::USER),
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
    ]
  );
  let first_user = entry
    .projection
    .committed()
    .iter()
    .position(|message| message["content"] == "first note")
    .unwrap();
  let notice = entry
    .projection
    .committed()
    .iter()
    .position(|message| message["role"] == event_types::MODEL_FALLBACK_NOTICE)
    .unwrap();
  let second_user = entry
    .projection
    .committed()
    .iter()
    .position(|message| message["content"] == "second note")
    .unwrap();
  assert!(first_user < notice && notice < second_user);
}

/// Two switches in one gap each place their notice, in order.
#[tokio::test]
async fn two_switches_each_place_their_notice() {
  let (_home, features, session_id) =
    worker_context(&format!("two-switches-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  two_run_worker(
    store,
    &session_id,
    "synthetic-a",
    &[
      switch_event("synthetic-a", "synthetic-b", "2026-10-17T09:00:11Z"),
      switch_event("synthetic-b", "synthetic-a", "2026-10-17T09:00:13Z"),
    ],
    true,
  )
  .await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  assert_eq!(
    event_types_of(&entry),
    [
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
      json!(event_types::QUOTA_FAILOVER),
      json!(event_types::QUOTA_FAILOVER),
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
    ]
  );
  let notices = fallback_notices(&entry);
  assert_eq!(notices.len(), 2);
  assert_eq!(notices[0]["configured_model"], "Synthetic A");
  assert_eq!(notices[0]["served_models"], json!(["Synthetic B"]));
  assert_eq!(notices[1]["configured_model"], "Synthetic B");
  assert_eq!(notices[1]["served_models"], json!(["Synthetic A"]));
}

/// A worker whose second run is still live places the switch before that run's header too.
#[tokio::test]
async fn a_switch_before_a_live_run_sits_before_its_header() {
  let (_home, features, session_id) =
    worker_context(&format!("live-run-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  two_run_worker(
    store,
    &session_id,
    "synthetic-b",
    &[switch_event("synthetic-a", "synthetic-b", "2026-10-17T09:00:12Z")],
    false,
  )
  .await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  assert_eq!(
    event_types_of(&entry),
    [
      json!(event_types::RUN_HEADER),
      json!(event_types::RUN_END),
      json!(event_types::QUOTA_FAILOVER),
      json!(event_types::RUN_HEADER),
    ]
  );
  assert_eq!(entry.active_run_id.as_deref(), Some("run-second"));
  let notices = fallback_notices(&entry);
  assert_eq!(notices.len(), 1);
  assert!(!for_you::is_for_you_row(&notices[0]), "a switch takes no For-you row");
}
