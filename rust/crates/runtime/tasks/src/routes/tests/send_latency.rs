//! One browser send through the real `send_message` route while other sessions' writes queue on the control lock.

use std::time::Duration;

use super::*;

/// A send stays quick while other sessions' record writes are slow and queued on the control lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_send_is_answered_within_two_seconds_behind_slow_record_writes() {
  const WRITERS: usize = 10;
  let (_home, tasks) = feature_context(RuntimeHooks::new());
  let store = Arc::clone(&tasks.features.store);
  create_upload_session(&tasks.features, "synthetic-slow-send").await;
  create_upload_session(&tasks.features, "synthetic-writer").await;
  let run: RunRecord = serde_json::from_value(
    json!({"id": "synthetic-run", "session_id": "synthetic-writer", "kind": "work"}),
  )
  .unwrap();
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, "synthetic-writer", run, None).await.unwrap();
  guard.release().await.unwrap();
  charliebot_store::write_faults::slow_run_record_writes(&store, Duration::from_millis(400));
  let writers: Vec<_> = (0..WRITERS)
    .map(|_| {
      let store = Arc::clone(&store);
      tokio::spawn(async move {
        loop {
          let fields = serde_json::Map::from_iter([("model".to_string(), json!("synthetic"))]);
          store.record_observation("synthetic-writer", "synthetic-run", fields).await.unwrap();
        }
      })
    })
    .collect();
  tokio::time::sleep(Duration::from_millis(200)).await;

  let started = Instant::now();
  let response = send_operator(
    &routes(&tasks),
    "/api/chat/synthetic-slow-send/message",
    br#"{"content":"synthetic message","request_id":"slow-send"}"#.to_vec(),
    Some("application/json"),
  )
  .await;
  let elapsed = started.elapsed();
  println!("send answered in {} ms", elapsed.as_millis());
  writers.iter().for_each(tokio::task::JoinHandle::abort);
  assert_accepted(response).await;
  assert!(elapsed < Duration::from_secs(2), "the send took {elapsed:?}");
}

/// Fails its launch only after a send has stopped waiting for the dispatch.
struct LateFailingExecutor;

impl dispatch::DispatchExecutor for LateFailingExecutor {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [charliebot_store::ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async {
      tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
      Err(StoreError::conflict(vec!["run already active".to_string()]))
    })
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_dispatch_failure_after_the_early_answer_reaches_the_session_chat() {
  let (_home, tasks) = feature_context(RuntimeHooks::new());
  let features = &tasks.features;
  create_upload_session(features, "synthetic-late-failure").await;
  tasks.dispatch.set_executor(Some(Arc::new(LateFailingExecutor)));

  let response = send_operator(
    &routes(&tasks),
    "/api/chat/synthetic-late-failure/message",
    br#"{"content":"stored","request_id":"late-failure"}"#.to_vec(),
    Some("application/json"),
  )
  .await;
  assert_eq!(response.status(), StatusCode::ACCEPTED);
  let body = response_json(response).await;
  assert_eq!(body["reason"], "dispatch is still running");

  for _ in 0..100 {
    let events = features.store.load_all_facts_view_sync("synthetic-late-failure").unwrap();
    if events.iter().any(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::ERROR)
        && event.get("content").and_then(CompactValue::as_str) == Some("run already active")
    }) {
      return;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  }
  panic!("the session chat holds no error event for the failed dispatch");
}

/// The answer to a send waits for the message's sync: a send whose sync fails is not accepted.
#[tokio::test]
#[ignore = "integration"]
async fn a_send_whose_message_does_not_reach_disk_is_not_accepted() {
  let (_home, tasks) = feature_context(RuntimeHooks::new());
  let features = &tasks.features;
  create_upload_session(features, "synthetic-unsynced").await;
  let _fault = charliebot_store::write_faults::inject_append_sync_fault(
    &features.store,
    &features.store.chat_events_path("synthetic-unsynced"),
    1,
    5,
  );

  let response = send_operator(
    &routes(&tasks),
    "/api/chat/synthetic-unsynced/message",
    br#"{"content":"unsynced","request_id":"unsynced"}"#.to_vec(),
    Some("application/json"),
  )
  .await;
  assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}
