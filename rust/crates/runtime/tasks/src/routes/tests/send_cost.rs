//! One agent `session send` through the real `session_message` route, on a receiver with many finished runs and a large
//! chat log. The read count comes from the store's run-record read counter; each phase is timed on its own.

use super::*;
use charliebot_store::run_records::RunOutcome;
use std::sync::atomic::{AtomicBool, Ordering};

const RECEIVER: &str = "synthetic-receiver";
const SENDER: &str = "synthetic-sender";
const SENDER_RUN: &str = "synthetic-sender-run";

/// Build `runs` finished runs on the receiver, each with one admitted input, and pad its chat log to `log_bytes`.
async fn receiver_with_finished_runs(tasks: &Arc<TaskRuntime>, runs: usize, log_bytes: usize) {
  let features = &tasks.features;
  create_upload_session(features, RECEIVER).await;
  append_filler_events(&features.store.session_dir(RECEIVER).join("data").join("chat_events.jsonl"), log_bytes);
  features.store.invalidate_cache(RECEIVER);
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
    };
    let guard = features.store.control_lock().await;
    features.store.register_run_locked(&guard, RECEIVER, record, None).await.unwrap();
    drop(guard);
    features.store.record_launch(RECEIVER, &run_id, 424242, "12345").await.unwrap();
    tasks.dispatch.finish_run(RECEIVER, &run_id, RunOutcome::new(RunOutcomeKind::Success)).await.unwrap();
  }
}

/// Append assistant filler events (no inputs, no run facts) until the file holds at least `bytes` more bytes.
fn append_filler_events(path: &std::path::Path, bytes: usize) {
  use std::io::Write;
  let content = "x".repeat(2000);
  let mut text = String::with_capacity(bytes + 4096);
  let mut index = 0;
  while text.len() < bytes {
    let line = json!({
      "id": format!("filler-{index}"),
      "type": "assistant",
      "timestamp": "2026-12-16T00:00:00Z",
      "content": content,
    });
    text.push_str(&line.to_string());
    text.push('\n');
    index += 1;
  }
  let mut file = std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
  file.write_all(text.as_bytes()).unwrap();
}

/// The task objects over an existing home: a new store, so its caches start cold.
fn runtime_over_home(home: &tempfile::TempDir) -> Arc<TaskRuntime> {
  let features = charliebot_services::test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let tasks = crate::test_support::task_runtime_over(features);
  tasks.dispatch.set_executor(None);
  tasks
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

/// Run a synchronous phase and print its time and run-record reads.
fn phase(label: &str, store: &charliebot_store::Store, body: impl FnOnce()) {
  let reads = store.run_record_read_count();
  let started = Instant::now();
  body();
  eprintln!(
    "send_cost phase={label} elapsed_ms={:.1} run_record_reads={}",
    started.elapsed().as_secs_f64() * 1e3,
    store.run_record_read_count() - reads
  );
}

fn env_count(name: &str, default: usize) -> usize {
  std::env::var(name)
    .map_or(default, |value| value.parse().unwrap_or_else(|error| panic!("{name} must be a count: {error}")))
}

/// The split of one send on a cold and then a warm receiver, on the host as it is: `--ignored --nocapture`, through
/// `dev/remote-run/cargo-slot.sh`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn send_cost_split() {
  measure_split().await;
}

/// The same split with one spinning thread per core running through it, so every core of the host is busy.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement"]
async fn send_cost_split_all_cores_busy() {
  let stop = Arc::new(AtomicBool::new(false));
  let cores = std::thread::available_parallelism().map_or(1, usize::from);
  let spinners: Vec<_> = (0..cores)
    .map(|_| {
      let stop = Arc::clone(&stop);
      std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
          std::hint::spin_loop();
        }
      })
    })
    .collect();
  measure_split().await;
  stop.store(true, Ordering::Relaxed);
  for spinner in spinners {
    spinner.join().expect("a spinning thread ends");
  }
}

/// One send's split, sized by `SEND_COST_RUNS` finished runs and a `SEND_COST_LOG_MB` chat log (defaults: 6744 runs and
/// 84 MB, the measured sizes).
async fn measure_split() {
  let loadavg = std::fs::read_to_string("/proc/loadavg").expect("the host exposes /proc/loadavg");
  eprintln!("send_cost loadavg={}", loadavg.trim());
  let runs = env_count("SEND_COST_RUNS", 6744);
  let log_mb = env_count("SEND_COST_LOG_MB", 84);
  let (home, tasks) = feature_context(RuntimeHooks::new());
  create_upload_session(&tasks.features, SENDER).await;
  receiver_with_finished_runs(&tasks, runs, log_mb << 20).await;
  let token = register_agent_run(&tasks.features, SENDER, SENDER_RUN).await;

  // The first send on a fresh store is the cold send: the chat log and the run listings come from disk in it.
  let cold = runtime_over_home(&home);
  let store = &cold.features.store;
  let reads = store.run_record_read_count();
  let started = Instant::now();
  let status = send_to_receiver(&routes(&cold), &token, "cold send").await;
  eprintln!(
    "send_cost phase=cold_full_send elapsed_ms={:.1} status={status} run_record_reads={}",
    started.elapsed().as_secs_f64() * 1e3,
    store.run_record_read_count() - reads
  );

  // The cold split: each phase on its own fresh store, so each starts from disk.
  let split = runtime_over_home(&home);
  let store = &split.features.store;
  phase("cold_chat_log_load", store, || {
    store.load_chat_events_sync(RECEIVER).unwrap();
  });
  phase("cold_run_listing", store, || {
    store.list_run_records_sync(RECEIVER).unwrap();
  });
  let reads = store.run_record_read_count();
  let started = Instant::now();
  split.dispatch.all_pending_inputs(RECEIVER).unwrap();
  eprintln!(
    "send_cost phase=cold_pending_inputs elapsed_ms={:.1} run_record_reads={}",
    started.elapsed().as_secs_f64() * 1e3,
    store.run_record_read_count() - reads
  );

  // The warm split and send: the same store, its caches primed by the send before.
  let warm = runtime_over_home(&home);
  let warm_router = routes(&warm);
  let store = &warm.features.store;
  send_to_receiver(&warm_router, &token, "prime the warm store").await;
  phase("warm_pending_inputs", store, || {
    warm.dispatch.all_pending_inputs(RECEIVER).unwrap();
  });
  let reads = store.run_record_read_count();
  let started = Instant::now();
  warm.dispatch.dispatch_pending(RECEIVER).await.unwrap();
  eprintln!(
    "send_cost phase=warm_dispatch_pending elapsed_ms={:.1} run_record_reads={}",
    started.elapsed().as_secs_f64() * 1e3,
    store.run_record_read_count() - reads
  );
  let reads = store.run_record_read_count();
  let started = Instant::now();
  let status = send_to_receiver(&warm_router, &token, "warm send").await;
  eprintln!(
    "send_cost phase=warm_full_send elapsed_ms={:.1} status={status} run_record_reads={}",
    started.elapsed().as_secs_f64() * 1e3,
    store.run_record_read_count() - reads
  );
}

/// One send reads the receiver's run records at most once: a single listing of its runs, and no per-run reads after it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn one_send_reads_each_run_record_at_most_once() {
  const RUNS: usize = 12;
  let (_home, tasks) = feature_context(RuntimeHooks::new());
  create_upload_session(&tasks.features, SENDER).await;
  receiver_with_finished_runs(&tasks, RUNS, 0).await;
  let token = register_agent_run(&tasks.features, SENDER, SENDER_RUN).await;
  let router = routes(&tasks);
  let store = &tasks.features.store;
  let before = store.run_record_read_count();
  assert_eq!(send_to_receiver(&router, &token, "counted send").await, StatusCode::OK);
  let reads = store.run_record_read_count() - before;
  // The receiver's runs are read once each, and the sender's own run record authenticates the send with one read.
  assert!(reads <= RUNS as u64 + 1, "one send read {reads} run records for {RUNS} finished runs");
}
