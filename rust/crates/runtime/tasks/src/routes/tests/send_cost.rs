//! One agent `session send` through the real `session_message` route, on a receiver with finished runs. The read count
//! comes from the store's run-record read counter.

use super::*;
use charliebot_store::run_records::RunOutcome;

const RECEIVER: &str = "synthetic-receiver";
const SENDER: &str = "synthetic-sender";
const SENDER_RUN: &str = "synthetic-sender-run";

/// Build `runs` finished runs on the receiver, each with one admitted input.
async fn receiver_with_finished_runs(tasks: &Arc<TaskRuntime>, runs: usize) {
  let features = &tasks.features;
  create_upload_session(features, RECEIVER).await;
  for index in 0..runs {
    let input = tasks
      .dispatch
      .admit_input(
        RECEIVER,
        event_types::USER,
        &format!("synthetic input {index}"),
        control_events::ACTOR_USER,
        json!({}),
      )
      .await
      .unwrap();
    let input_id = input.get("id").and_then(CompactValue::as_str).unwrap().to_string();
    let run_id = format!("finished-run-{index:05}");
    let record = RunRecord {
      charliebot_home: None,
      id: run_id.clone(),
      session_id: RECEIVER.to_string(),
      kind: RunKind::ManagerTurn,
      input_event_ids: vec![input_id],
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: None,
      model: None,
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: None,
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
      output_keys: Vec::new(),
      extra: Map::new(),
    };
    let guard = features.store.control_lock().await;
    features.store.register_run_locked(&guard, RECEIVER, record, None).await.unwrap();
    drop(guard);
    features.store.record_launch(RECEIVER, &run_id, 424242, "12345").await.unwrap();
    tasks
      .dispatch
      .finish_run(RECEIVER, &run_id, RunOutcome::new(RunOutcomeKind::Success))
      .await
      .unwrap();
  }
}

async fn send_to_receiver(router: &Router, token: &str, content: &str) -> StatusCode {
  let body = json!({"target_session_id": RECEIVER, "content": content}).to_string();
  send_body(
    router,
    Method::POST,
    "/api/internal/session-message",
    body.into_bytes(),
    Some("application/json"),
    Some(&format!("Bearer {token}")),
  )
  .await
  .status()
}

/// One send reads the receiver's run records at most once: a single listing of its runs, and no per-run reads after it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn one_send_reads_each_run_record_at_most_once() {
  const RUNS: usize = 12;
  let (_home, tasks) = feature_context(RuntimeHooks::new());
  create_upload_session(&tasks.features, SENDER).await;
  receiver_with_finished_runs(&tasks, RUNS).await;
  let token = register_agent_run(&tasks.features, SENDER, SENDER_RUN).await;
  let router = routes(&tasks);
  let store = &tasks.features.store;
  let before = store.run_record_read_count();
  assert_eq!(send_to_receiver(&router, &token, "counted send").await, StatusCode::OK);
  let reads = store.run_record_read_count() - before;
  // The receiver's runs are read once each, and the sender's own run record authenticates the send with one read.
  assert!(reads <= RUNS as u64 + 1, "one send read {reads} run records for {RUNS} finished runs");
}
