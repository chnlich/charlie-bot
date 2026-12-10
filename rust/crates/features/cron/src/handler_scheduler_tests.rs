use std::sync::Arc;
use std::time::Duration;

use charliebot_registry::context::FeatureContext;
use charliebot_store::metadata::{LAST_RUN_STATUS, SessionMetadata, TASK_SCHEDULE_SLOTS};
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};

use crate::handler_runs::HandlerRuns;
use crate::scheduler::CronScheduler;
use crate::test_support::{feature_context, feature_context_with_repo_root, release_slow_handler, write_task};

fn task_status(meta: &SessionMetadata, task_name: &str) -> Option<Value> {
  meta.extra.get(TASK_SCHEDULE_SLOTS)?.get(task_name)?.get(LAST_RUN_STATUS).cloned()
}

async fn wait_for_status(features: &FeatureContext, session_id: &str, task_name: &str, status: &str) {
  tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let meta = features.store.get_session(session_id).await.unwrap().unwrap();
      if task_status(&meta, task_name) == Some(json!(status)) {
        break;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("scheduled handler reaches its expected status");
}

#[tokio::test]
async fn a_slow_handler_does_not_hold_up_another_due_handler() {
  let (home, features) = feature_context();
  let slow_path = write_task(
    home.path(),
    "a-slow-handler",
    &json!({"cron":"* * * * *","handler":"slow_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let fast_path = write_task(
    home.path(),
    "b-fast-handler",
    &json!({"cron":"0 8 * * *","handler":"waiting_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&features));
  let clock = Utc.with_ymd_and_hms(2026, 1, 5, 8, 0, 30).unwrap();

  scheduler.tick_at(clock).await.unwrap();

  let slow_binding: Value = serde_yaml::from_str(&std::fs::read_to_string(slow_path).unwrap()).unwrap();
  let slow_session = slow_binding["session_id"].as_str().unwrap();
  let fast_binding: Value = serde_yaml::from_str(&std::fs::read_to_string(fast_path).unwrap()).unwrap();
  let fast_session = fast_binding["session_id"].as_str().unwrap();
  wait_for_status(&features, fast_session, "b-fast-handler", "success").await;
  assert!(scheduler.handler_is_running("a-slow-handler"));
  let slow_meta = features.store.get_session(slow_session).await.unwrap().unwrap();
  assert_ne!(task_status(&slow_meta, "a-slow-handler"), Some(json!("success")));

  // The slow handler is held open by the test, so the fast task's success above happened during its run.
  release_slow_handler();
  wait_for_status(&features, slow_session, "a-slow-handler", "success").await;
  tokio::time::timeout(Duration::from_secs(5), async {
    while scheduler.handler_is_running("a-slow-handler") {
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
  })
  .await
  .expect("the slow handler task ends");
}

/// A handler that fails records its fire as failed, and the bound session receives the whole error, cause included.
#[tokio::test]
async fn a_failed_handler_fire_is_recorded_failed_and_its_full_error_reaches_the_bound_session() {
  let (home, features) = feature_context();
  let path = write_task(
    home.path(),
    "failing-handler",
    &json!({"cron":"0 8 * * *","handler":"failing_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&features));
  scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 8, 0, 30).unwrap()).await.unwrap();

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  wait_for_status(&features, session_id, "failing-handler", "failed").await;
  let events = features.store.load_chat_events_sync(session_id).unwrap();
  let result = events
    .iter()
    .find(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
    .expect("the failed fire posts its result to the bound session");
  assert_eq!(result["status"].as_str(), Some(charliebot_core::event_types::HANDLER_STATUS_ERROR));
  let message = result["message"].as_str().unwrap();
  assert!(message.contains("capturing run run-claude"), "{message}");
  assert!(message.contains("run run-claude does not split"), "{message}");
  assert!(message.contains("its result to 31"), "{message}");
}

#[tokio::test]
async fn stopping_waits_for_an_active_handler_to_finish() {
  let runs = HandlerRuns::default();
  let started = Arc::new(tokio::sync::Notify::new());
  let finish = Arc::new(tokio::sync::Notify::new());
  let handler_started = Arc::clone(&started);
  let handler_finish = Arc::clone(&finish);
  assert!(runs.start("slow-handler".to_string(), async move {
    handler_started.notify_one();
    handler_finish.notified().await;
  }));
  started.notified().await;

  let stopping_runs = runs.clone();
  let stopping = tokio::spawn(async move { stopping_runs.stop().await.unwrap() });
  tokio::task::yield_now().await;

  assert!(!stopping.is_finished());
  assert!(runs.is_running("slow-handler"));
  finish.notify_one();
  stopping.await.unwrap();
  assert!(!runs.is_running("slow-handler"));
}

/// A `remote_tree_sweep` fire whose runner exits 87 is recorded as failed, and its `handler_result` row carries the
/// exit status and the runner's stderr.
#[tokio::test]
async fn a_failed_remote_tree_sweep_fire_is_recorded_failed_with_the_runner_status() {
  use std::os::unix::fs::PermissionsExt;

  let repo = tempfile::tempdir().expect("a temporary checkout");
  let runner = repo.path().join("dev/remote-run/run.sh");
  std::fs::create_dir_all(runner.parent().expect("the runner has a directory")).expect("the runner directory");
  std::fs::write(
    &runner,
    "#!/usr/bin/env bash\necho 'remote-run: The connectivity check to build-host failed (exit 7).' >&2\nexit 87\n",
  )
  .expect("the runner stub");
  std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).expect("an executable runner stub");
  let (home, features) = feature_context_with_repo_root(repo.path());
  let task_path = write_task(
    home.path(),
    "remote-tree-sweep",
    &json!({"cron":"17 * * * *","handler":"remote_tree_sweep","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&features));
  let clock = Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap();

  scheduler.tick_at(clock).await.unwrap();

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  // The fire writes its status before its handler_result row, so the row is the last thing a finished fire writes.
  let events = tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let events = features.store.load_chat_events_sync(session_id).unwrap();
      if events.iter().any(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT)) {
        return events;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the fire writes a handler_result row");
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "remote-tree-sweep"), Some(json!("failed")));
  let result = events
    .iter()
    .find(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
    .expect("the fire writes a handler_result row");
  assert_eq!(result["status"].as_str(), Some(charliebot_core::event_types::HANDLER_STATUS_ERROR));
  let message = result["message"].as_str().unwrap();
  assert!(message.contains("exit status 87"), "{message}");
  assert!(message.contains("The connectivity check to build-host failed (exit 7)."), "{message}");
}
