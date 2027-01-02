use super::{
  TaskExecutionAdapter, free_disk_gib, free_disk_gib_from_statvfs, is_out_of_space_error,
  native_continuation_matches, nearest_existing_ancestor,
};
use charliebot_core::config::BackendOption;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::{StoreError, control_events};
use serde_json::Value;
use std::sync::Arc;
use tempfile::TempDir;

use crate::task_runtime::TaskRuntime;

#[test]
fn out_of_space_errors_are_found_through_context_and_cause() {
  let enospc = std::io::Error::from_raw_os_error(libc::ENOSPC);
  let wrapped = anyhow::Error::new(enospc).context("launch evidence write failed");
  assert!(is_out_of_space_error(wrapped.as_ref()));

  let edquot = std::io::Error::from_raw_os_error(libc::EDQUOT);
  assert!(is_out_of_space_error(&edquot));
  assert!(!is_out_of_space_error(&std::io::Error::from_raw_os_error(libc::EACCES)));
}

#[test]
fn out_of_space_text_from_a_flattened_store_error_is_found() {
  let flattened = StoreError::new(format!(
    "/synthetic/home/sessions/node/data/runs/run-1/metadata.json: {}",
    std::io::Error::from_raw_os_error(libc::ENOSPC)
  ));
  assert!(is_out_of_space_error(&flattened));
  let other = StoreError::new("/synthetic/home/sessions: Permission denied (os error 13)");
  assert!(!is_out_of_space_error(&other));
}

#[test]
fn nearest_existing_ancestor_returns_the_closest_existing_path() {
  let directory = tempfile::tempdir().expect("temporary directory exists");
  let ancestor = directory.path().join("existing");
  std::fs::create_dir(&ancestor).expect("the test ancestor is created");
  let missing = ancestor.join("not-created").join("worktree");
  assert_eq!(nearest_existing_ancestor(&missing).unwrap(), ancestor.as_path());
}

#[test]
fn free_disk_gib_arithmetic_uses_available_blocks_and_fragment_size() {
  assert_eq!(free_disk_gib_from_statvfs(4, 1024 * 1024 * 1024), 4.0);
}

#[test]
fn free_disk_gib_probes_the_nearest_existing_ancestor_of_a_missing_path() {
  let root = tempfile::tempdir().unwrap();
  assert!(free_disk_gib(root.path()).unwrap() > 0.0);
  assert!(free_disk_gib(&root.path().join("missing").join("child")).unwrap() > 0.0);
}

/// A backend that reloads instructions into a resumed conversation continues under a changed prompt hash; one that
/// does not starts fresh. A missing anchor, another backend or another model starts fresh on both.
#[test]
fn manager_native_continuation_requires_anchor_backend_and_model_match() {
  let option = BackendOption {
    id: "synthetic-backend".to_string(),
    label: "Synthetic backend".to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "synthetic".to_string(),
    type_fields: Default::default(),
    visible: true,
    manager_turns_only: false,
  };
  // Entries that differ from `option` in one thing each, and one that differs only in what keeps the conversation.
  let entry = |id: &str, fields: &[(&str, &str)]| {
    let mut entry = BackendOption { id: id.to_string(), label: id.to_string(), ..option.clone() };
    for (key, value) in fields {
      entry.type_fields.insert((*key).into(), (*value).into());
    }
    entry
  };
  let mut cfg = charliebot_core::test_support::synthetic_config("/synthetic/home");
  cfg.backends.options = vec![
    entry("synthetic-other-key", &[("credential", "synthetic-key")]),
    entry("synthetic-other-endpoint", &[("api_base", "http://other.invalid")]),
    entry("synthetic-backend-on-another-login", &[("account", "other-login")]),
    BackendOption { model: "other-model".to_string(), ..entry("synthetic-other-model", &[]) },
  ];
  let matches = |held: Option<&str>, hash: &str, backend: &str, model: &str, reloads: bool| {
    native_continuation_matches(
      held,
      Some(hash),
      Some(backend),
      Some(model),
      "snapshot-hash",
      &cfg,
      &option,
      reloads,
    )
  };
  let (held, backend, model) = (Some("native-session"), "synthetic-backend", "synthetic-model");
  for reloads in [false, true] {
    assert!(matches(held, "snapshot-hash", backend, model, reloads));
    assert!(!matches(None, "snapshot-hash", backend, model, reloads));
    assert!(!matches(held, "snapshot-hash", "other-backend", model, reloads));
    assert!(!matches(held, "snapshot-hash", backend, "other-model", reloads));
  }
  assert!(matches(held, "snapshot-hash", "synthetic-other-key", model, true));
  // Another endpoint, account login or model holds another conversation.
  for other in
    ["synthetic-other-endpoint", "synthetic-backend-on-another-login", "synthetic-other-model"]
  {
    assert!(!matches(held, "snapshot-hash", other, model, true), "{other}");
  }
  assert!(matches(held, "old-hash", backend, model, true));
  assert!(!matches(held, "old-hash", backend, model, false));
  assert!(native_continuation_matches(
    held,
    None,
    Some(backend),
    Some(model),
    "snapshot-hash",
    &cfg,
    &option,
    true
  ));
  assert!(!native_continuation_matches(
    held,
    None,
    Some(backend),
    Some(model),
    "snapshot-hash",
    &cfg,
    &option,
    false
  ));
}

#[tokio::test]
async fn the_startup_step_inserts_the_master_queue_that_reports_an_idle_session() {
  use std::sync::Arc;

  use crate::test_support::task_runtime_over;
  use charliebot_services::RuntimeHooks;

  let home = tempfile::tempdir().expect("temporary directory exists");
  let features =
    charliebot_services::test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let tasks = task_runtime_over(Arc::clone(&features));

  let busy = crate::master_queue::session_is_busy(&tasks.queue, "synthetic-session");
  assert!(!busy, "no turn runs in an idle queue");
}

#[tokio::test]
async fn a_running_turn_reports_the_session_busy_and_acknowledges_a_delivered_input() {
  use std::sync::Arc;
  use std::sync::atomic::{AtomicBool, Ordering};
  use std::time::Duration;

  use crate::master_queue::PersistAndBroadcastFn;
  use crate::master_state::{MasterTurnRequest, TaskRunBinding};
  use crate::test_support::task_runtime_over;
  use charliebot_services::RuntimeHooks;
  use charliebot_store::metadata::{SessionMetadata, TaskProfile};
  use tokio::sync::Notify;

  let home = tempfile::tempdir().expect("temporary directory exists");
  crate::test_fixtures::write_checkout(home.path());
  let features =
    charliebot_services::test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let tasks = task_runtime_over(Arc::clone(&features));

  let queue = Arc::clone(&tasks.queue);
  let entered = Arc::new(Notify::new());
  let release = Arc::new(Notify::new());
  let first_persist = Arc::new(AtomicBool::new(true));
  let mut callbacks = queue.session_callbacks(
    Arc::clone(&features),
    Arc::clone(&tasks.completion),
    Arc::new(|_| Ok((false, String::new()))),
  );
  callbacks.persist_and_broadcast = {
    let entered = Arc::clone(&entered);
    let release = Arc::clone(&release);
    let first_persist = Arc::clone(&first_persist);
    let persist: PersistAndBroadcastFn = Arc::new(move |_session_id, _event| {
      let should_pause = first_persist.swap(false, Ordering::AcqRel);
      let entered = Arc::clone(&entered);
      let release = Arc::clone(&release);
      Box::pin(async move {
        if should_pause {
          entered.notify_one();
          release.notified().await;
        }
        Ok(())
      })
    });
    persist
  };
  callbacks.after_round = None;

  let session_id = "synthetic-running-session";
  let request = MasterTurnRequest {
    cfg: features.config.get().expect("the config loads"),
    session_meta: SessionMetadata::new(
      session_id,
      "Synthetic running session",
      TaskProfile::Manager,
    ),
    user_content: "synthetic turn".to_string(),
    callbacks,
    user_event_ids: vec!["input-first".to_string(), "input-second".to_string()],
    task_instructions: String::new(),
    task_run: TaskRunBinding {
      session_id: session_id.to_string(),
      run_id: "synthetic-run".to_string(),
      transport_dir: home.path().join("transport"),
      fresh_native_context: false,
    },
    on_task_spawn: Arc::new(|_pid, _pid_start| Box::pin(async { Ok(()) })),
    on_task_finish: Arc::new(|_cc_session_id, _exit_code, _extras, _done_event, _run_error| {
      Box::pin(async { Ok(false) })
    }),
    backend_option: None,
    extra_claude_flags: None,
    uploaded_files: None,
    extra_env: None,
  };
  let queue_task = {
    let queue = Arc::clone(&queue);
    tokio::spawn(async move { queue.run_message(request).await })
  };

  tokio::time::timeout(Duration::from_secs(1), entered.notified())
    .await
    .expect("the running turn reaches its refusal callback");
  assert!(queue.session_is_busy(session_id), "the running turn makes the session busy");
  // A mid-turn delivery joins the live item's batch, which becomes the turn's master_done input ids.
  let mut acked = vec!["input-first".to_string(), "input-second".to_string()];
  crate::midturn_delivery::record_ack(
    &mut acked,
    "synthetic-run",
    &serde_json::json!({
      "type": charliebot_core::event_types::INPUT_DELIVERED,
      "input_event_id": "input-delivered",
      "run_id": "synthetic-run",
    }),
  )
  .expect("the delivered input is acknowledged");
  assert_eq!(acked, ["input-first", "input-second", "input-delivered"]);
  release.notify_one();
  queue_task.await.expect("the queue task joins").expect("the turn settles");
  queue.shutdown().await.expect("the queue shuts down");
  assert!(!queue.session_is_busy(session_id), "the settled turn leaves the session idle");
}

#[tokio::test]
async fn await_terminal_reuses_one_node_state_fold_across_polls() {
  use std::sync::Arc;

  use crate::test_fixtures;
  use serde_json::json;

  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let meta =
    test_fixtures::manager_session(features, "await-terminal-count", "fable", None, "claude-await")
      .await;
  features
    .store
    .append_chat_event(&meta.id, json!({"type":"user","content":"synthetic input"}))
    .await
    .unwrap();
  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"type":"run_finished","run_id":"terminal-count","outcome":"success"}),
    )
    .await
    .unwrap();
  let adapter = Arc::clone(&tasks.adapter);
  let event_count = features.store.load_chat_events_shared_sync(&meta.id).unwrap().len() as u64;
  let before = features.store.history_work();

  assert_eq!(adapter.await_terminal(&meta.id, "terminal-count").await.unwrap(), "success");
  assert_eq!(adapter.await_terminal(&meta.id, "terminal-count").await.unwrap(), "success");

  let after = features.store.history_work();
  assert_eq!(after.node_state_full_folds - before.node_state_full_folds, 1);
  assert_eq!(after.node_state_folded_events - before.node_state_folded_events, event_count);
}

#[tokio::test]
async fn launch_history_helpers_reuse_one_facts_fold_and_shared_event_list() {
  use std::sync::Arc;

  use charliebot_core::config::BackendOption;
  use charliebot_store::HistoryWork;
  use charliebot_store::run_records::RunKind;
  use serde_json::json;

  use crate::prompts::PromptSnapshot;
  use crate::test_fixtures;

  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let meta = test_fixtures::manager_session(
    features,
    "launch-history-count",
    "fable",
    None,
    "claude-launch",
  )
  .await;
  for (id, content) in [("input-a", "first input"), ("input-b", "second input")] {
    features
      .store
      .append_chat_event(&meta.id, json!({"id":id,"type":"user","content":content}))
      .await
      .unwrap();
  }
  let guard = features.store.control_lock().await;
  let mut previous = super::worker_run_record(&meta.id, "run-a", "fable", None);
  previous.input_event_ids = vec!["input-a".to_string()];
  let mut current = super::worker_run_record(&meta.id, "run-b", "fable", None);
  current.input_event_ids = vec!["input-b".to_string()];
  features.store.register_run_locked(&guard, &meta.id, previous, None).await.unwrap();
  features.store.register_run_locked(&guard, &meta.id, current.clone(), None).await.unwrap();
  drop(guard);
  let event_count = features.store.load_chat_events_shared_sync(&meta.id).unwrap().len() as u64;
  features.store.evict_recovery_history(&meta.id);
  let adapter = Arc::clone(&tasks.adapter);
  let option = BackendOption {
    id: "fable".to_string(),
    label: "Fable".to_string(),
    model: "claude-fable-5-1".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "cc-claude".to_string(),
    type_fields: Default::default(),
    visible: true,
    manager_turns_only: false,
  };
  let snapshot = PromptSnapshot::default();
  let before: HistoryWork = features.store.history_work();
  let history = features.store.load_all_facts_view_sync(&meta.id).unwrap();
  let facts = features.store.node_state(&meta.id).unwrap();

  let mut inherited = current.clone();
  adapter.inherit_worker_continuation(&meta, &mut inherited).await.unwrap();
  assert!(
    adapter
      .run_continuation(&meta, &current, &option, &snapshot, &facts, &facts.runs)
      .unwrap()
      .is_some()
  );
  assert_eq!(adapter.batch_only_context(&meta, &current).await.unwrap(), "second input");
  assert_eq!(adapter.work_description(&meta, &current).await.unwrap(), "second input");
  assert!(
    adapter
      .later_messages_section(&meta, &current, &history)
      .await
      .unwrap()
      .contains("second input")
  );

  let after = features.store.history_work();
  assert_eq!(
    after.full_folds - before.full_folds,
    1,
    "the launch's repeated fact queries share one node fold"
  );
  assert_eq!(
    after.event_history_views - before.event_history_views,
    1,
    "all builders reuse one history view"
  );
  assert_eq!(after.folded_events - before.folded_events, event_count);
  assert_eq!(
    after.owned_event_clones - before.owned_event_clones,
    0,
    "builders select from the shared event list"
  );
  assert_eq!(current.kind, RunKind::Work);
}

/// The worker's batch and work description select their inputs through the event-id index of sealed facts, so they read
/// no whole chat log however large the log grows.
#[tokio::test]
async fn worker_input_builders_read_no_log_when_the_log_grows() {
  use std::sync::Arc;

  use charliebot_store::HistoryWork;
  use serde_json::json;

  use crate::test_fixtures;

  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let meta = test_fixtures::manager_session(
    features,
    "worker-input-large-history",
    "fable",
    None,
    "claude-worker",
  )
  .await;
  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"id":"large-unrelated-history", "type":"assistant", "content":"x".repeat(256 * 1024)}),
    )
    .await
    .unwrap();
  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"id":"worker-input","type":"user","content":"Run the worker task"}),
    )
    .await
    .unwrap();
  let scan = features.store.scan_live_facts(&meta.id).unwrap().expect("the history scan completes");
  assert!(features.store.seal_scanned_facts(&meta.id, &scan).unwrap());
  features.store.evict_recovery_history(&meta.id);
  let mut run = super::worker_run_record(&meta.id, "worker-large-history-run", "fable", None);
  run.input_event_ids = vec!["worker-input".to_string()];
  let adapter = Arc::clone(&tasks.adapter);
  let before: HistoryWork = features.store.history_work();

  let batch = adapter.batch_only_context(&meta, &run).await.unwrap();
  let description = adapter.work_description(&meta, &run).await.unwrap();

  let after = features.store.history_work();
  assert_eq!(batch, "Run the worker task");
  assert_eq!(description, "Run the worker task");
  assert_eq!(after.file_reads - before.file_reads, 0, "the worker's inputs read no whole chat log");
  assert_eq!(
    after.full_folds - before.full_folds,
    0,
    "the worker's inputs select from sealed task facts"
  );
  assert_eq!(
    after.event_history_views - before.event_history_views,
    0,
    "the worker's inputs build no history view"
  );
}

/// The replay looks for the retry a failover registers. The store gives that retry the stable run id of the request,
/// so the id the replay compares is that stored id, not the request id.
#[test]
fn failover_retry_id_is_the_stored_id_of_the_failover_request() {
  let request = TaskExecutionAdapter::failover_request_id("session-id", "run-id");
  assert_eq!(
    TaskExecutionAdapter::failover_retry_id("session-id", "run-id"),
    control_events::stable_run_id("session-id", &request)
  );
}

/// A manager session whose `run-switch` run directory exists, and the pending intent of a turn-start switch on it.
async fn turn_start_switch_fixture(
  request_id: &str,
) -> (TempDir, Arc<TaskRuntime>, SessionMetadata, Value) {
  use charliebot_core::event_types;
  use serde_json::json;

  use crate::test_fixtures;

  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let meta =
    test_fixtures::manager_session(features, request_id, "fable", None, "claude-switch").await;
  std::fs::create_dir_all(features.store.run_dir(&meta.id, "run-switch")).unwrap();
  let intent = json!({
    "type": event_types::QUOTA_FAILOVER,
    "from": "member-a",
    "to": "member-b",
    "reason": event_types::QUOTA_REASON_SUBSCRIPTION_RESET,
    "set": "auto",
    "recovers_at": "",
  });
  (home, tasks, meta, intent)
}

/// The turn-start switch's event record finishes while another task holds the control lock, so the event still
/// stands before the launch it belongs to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_turn_start_switch_record_writes_while_the_control_lock_is_held() {
  use std::sync::Arc;
  use std::time::Duration;

  use charliebot_core::event_types;
  use charliebot_store::compact::CompactValue;

  let (_home, tasks, meta, intent) = turn_start_switch_fixture("turn-start-switch-lock").await;
  let features = &tasks.features;
  let guard = features.store.control_lock().await;
  let adapter = Arc::clone(&tasks.adapter);
  let switched = meta.clone();
  let write = tokio::spawn(async move {
    adapter.record_turn_start_switch(&switched, "run-switch", &intent).await
  });
  let recorded = tokio::time::timeout(Duration::from_secs(30), write)
    .await
    .expect("the switch record finishes while the control lock is held")
    .expect("the write task joins")
    .expect("the switch record writes");
  drop(guard);
  let (note, event) = recorded;
  assert!(!note.is_empty(), "the switch's note assembles");
  assert_eq!(event.get("type").and_then(CompactValue::as_str), Some(event_types::QUOTA_FAILOVER));
  assert!(event.get(event_types::QUOTA_FAILOVER_SUMMARY).is_some());
  let events = features.store.load_chat_events_sync(&meta.id).expect("the chat log reads");
  assert!(
    events.iter().any(|stored| {
      stored.get("type").and_then(CompactValue::as_str) == Some(event_types::QUOTA_FAILOVER)
    }),
    "the switch's quota_failover event is in the chat"
  );
}

/// The switch record and locked appends at the same moment leave whole lines, each event once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_switch_record_and_locked_appends_leave_each_event_once() {
  use std::collections::HashSet;
  use std::sync::Arc;
  use std::time::Duration;

  use charliebot_core::event_types;
  use serde_json::{Value, json};

  let (_home, tasks, meta, intent) = turn_start_switch_fixture("turn-start-switch-mixed").await;
  let features = &tasks.features;
  let store = Arc::clone(&features.store);
  let guard = store.control_lock().await;
  let adapter = Arc::clone(&tasks.adapter);
  let switched = meta.clone();
  let write = tokio::spawn(async move {
    adapter.record_turn_start_switch(&switched, "run-switch", &intent).await
  });
  for index in 0..4 {
    store
      .append_chat_event_locked(
        &guard,
        &meta.id,
        json!({"type": "user", "content": format!("locked-{index}")}),
      )
      .expect("the locked append writes");
  }
  tokio::time::timeout(Duration::from_secs(30), write)
    .await
    .expect("the switch record finishes while the control lock is held")
    .expect("the write task joins")
    .expect("the switch record writes");
  guard.release().await.expect("the control lock's durability wait completes");
  let path = store.chat_events_path(&meta.id);
  let text = std::fs::read_to_string(&path).expect("the chat log reads");
  let mut ids = HashSet::new();
  let (mut failovers, mut locked) = (0, 0);
  for line in text.lines() {
    let event: Value = serde_json::from_str(line).expect("every log line is whole JSON");
    let id = event["id"].as_str().expect("a log event names its id").to_string();
    assert!(ids.insert(id.clone()), "event {id} appears twice");
    if event["type"].as_str() == Some(event_types::QUOTA_FAILOVER) {
      failovers += 1;
    } else if event["content"].as_str().is_some_and(|text| text.starts_with("locked-")) {
      locked += 1;
    }
  }
  assert_eq!((failovers, locked), (1, 4), "each append landed once");
}
