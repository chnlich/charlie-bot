//! The transcript places the user messages that a worker received between its run blocks.

use charliebot_core::event_types;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{RunKind, RunOutcomeKind};
use serde_json::{Value, json};

use super::load_worker_transcript;
use super::tests::{finish_run, register_run, run_record, worker_context};

#[tokio::test]
async fn a_user_message_sits_between_the_run_blocks_it_falls_between() {
  let (_home, features, session_id) =
    worker_context(&format!("user-message-{}", uuid::Uuid::new_v4())).await;
  let store = features.store.as_ref();
  let first_started = UtcDateTime::parse("2026-10-17T09:00:00Z").unwrap();
  let first_ended = UtcDateTime::parse("2026-10-17T09:00:10Z").unwrap();
  let second_started = UtcDateTime::parse("2026-10-17T09:00:20Z").unwrap();
  let second_ended = UtcDateTime::parse("2026-10-17T09:00:30Z").unwrap();
  register_run(store, run_record("run-first", &session_id, RunKind::Work, Some(first_started)))
    .await;
  finish_run(store, &session_id, "run-first", RunOutcomeKind::Success, first_ended).await;
  store
    .append_chat_event(
      &session_id,
      json!({
        "type": event_types::USER,
        "id": "user-message-1",
        "content": "one more change",
        "actor": "user",
        "timestamp": "2026-10-17T09:00:12Z",
      }),
    )
    .await
    .unwrap();
  register_run(store, run_record("run-second", &session_id, RunKind::Work, Some(second_started)))
    .await;
  finish_run(store, &session_id, "run-second", RunOutcomeKind::Success, second_ended).await;

  let entry = load_worker_transcript(store, &session_id).unwrap();
  let types: Vec<Value> =
    entry.events.iter().map(|event| event.to_value()["type"].clone()).collect();
  assert_eq!(
    types,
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
