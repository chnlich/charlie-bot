use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use charliebot_core::test_support::LogCapture;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::{
  LAST_RUN_STATUS, LAST_SCHEDULED_RUN, SessionMetadata, TASK_SCHEDULE_SLOTS,
};
use charliebot_store::run_records::RunOutcomeKind;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::fire_runs::{FireRunKind, FireRuns};
use crate::scheduler::{CronScheduler, RunError};
use crate::test_support::{
  DiskFloor, LOW_DISK_FLOOR_GIB, OWNER_DM_FAILS_FILE, SCRIPTED_FAILURE_FILE,
  aborted_first_handler_started, feature_context, feature_context_on_home,
  feature_context_with_disk_floor, feature_context_with_repo_root, gated_handler_started,
  owner_dms, record_turns, release_gated_handler, release_slow_handler, write_task,
};

fn task_status(meta: &SessionMetadata, task_name: &str) -> Option<Value> {
  meta.extra.get(TASK_SCHEDULE_SLOTS)?.get(task_name)?.get(LAST_RUN_STATUS).cloned()
}

async fn wait_for_status(
  features: &FeatureContext,
  session_id: &str,
  task_name: &str,
  status: &str,
) {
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
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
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
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let clock = Utc.with_ymd_and_hms(2026, 1, 5, 8, 0, 30).unwrap();

  scheduler.tick_at(clock).await.unwrap();

  let slow_binding: Value =
    serde_yaml::from_str(&std::fs::read_to_string(slow_path).unwrap()).unwrap();
  let slow_session = slow_binding["session_id"].as_str().unwrap();
  let fast_binding: Value =
    serde_yaml::from_str(&std::fs::read_to_string(fast_path).unwrap()).unwrap();
  let fast_session = fast_binding["session_id"].as_str().unwrap();
  wait_for_status(&features, fast_session, "b-fast-handler", "success").await;
  assert!(scheduler.handler_is_running("a-slow-handler"));
  let slow_meta = features.store.get_session(slow_session).await.unwrap().unwrap();
  assert_eq!(task_status(&slow_meta, "a-slow-handler"), Some(json!("running")));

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

#[tokio::test]
async fn stopping_waits_for_an_active_handler_that_finishes_within_the_grace() {
  let runs = FireRuns::default();
  let started = Arc::new(Notify::new());
  let finish = Arc::new(Notify::new());
  let handler_started = Arc::clone(&started);
  let handler_finish = Arc::clone(&finish);
  assert!(
    runs
      .start(
        FireRunKind::Handler,
        "slow-handler".to_string(),
        "firing".to_string(),
        async move {
          handler_started.notify_one();
          handler_finish.notified().await;
        },
        async { Ok(()) }
      )
      .is_ok()
  );
  started.notified().await;

  let stopping_runs = runs.clone();
  let stopping =
    tokio::spawn(async move { stopping_runs.stop(Duration::from_secs(5)).await.unwrap() });
  tokio::task::yield_now().await;

  assert!(!stopping.is_finished());
  assert!(runs.is_running(FireRunKind::Handler, "slow-handler"));
  finish.notify_one();
  stopping.await.unwrap();
  assert!(!runs.is_running(FireRunKind::Handler, "slow-handler"));
}

fn handler_result_count(features: &FeatureContext, session_id: &str) -> usize {
  features
    .store
    .load_chat_events_sync(session_id)
    .unwrap()
    .iter()
    .filter(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
    .count()
}

/// A scheduled fire that the stop aborts leaves its slot due, so the next start runs the fire once.
#[tokio::test]
async fn a_fire_aborted_at_the_stop_runs_once_at_the_next_start() {
  let capture = LogCapture::default();
  let _guard = capture.install();
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "aborted-sweep",
    &json!({"cron":"17 * * * *","handler":"aborted_first_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let first = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let second = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());

  first.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 10, 0).unwrap()).await.unwrap();
  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  features
    .store
    .update_slot_entry_fields(
      session_id,
      "cron",
      TASK_SCHEDULE_SLOTS,
      "aborted-sweep",
      json!({LAST_RUN_STATUS: "success"}).as_object().unwrap().clone(),
    )
    .await
    .unwrap();
  first.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap()).await.unwrap();

  tokio::time::timeout(Duration::from_secs(5), aborted_first_handler_started())
    .await
    .expect("the first fire starts");

  // A zero grace aborts the first fire at once, while it still waits in its handler.
  first.fire_runs().stop(Duration::ZERO).await.unwrap();
  assert!(!first.handler_is_running("aborted-sweep"));
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "aborted-sweep"), Some(json!("success")), "the status is put back");
  assert_eq!(handler_result_count(&features, session_id), 0, "an aborted fire posts no row");
  assert!(
    !capture.text().contains("ERROR"),
    "an aborted fire adds no error line: {}",
    capture.text()
  );

  second.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 40, 0).unwrap()).await.unwrap();
  second.wait_for_handlers().await;
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "aborted-sweep"), Some(json!("success")));
  assert_eq!(
    handler_result_count(&features, session_id),
    1,
    "the next start runs the aborted fire once"
  );

  second.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 41, 0).unwrap()).await.unwrap();
  second.wait_for_handlers().await;
  assert_eq!(
    handler_result_count(&features, session_id),
    1,
    "the fire is not due again after it ran"
  );
}

/// A failed handler fire logs its whole error chain at error level, and its `handler_result` row carries the same chain.
/// A credential value of the profile is replaced in both, and the cause sits under its context in each.
#[tokio::test]
async fn a_failed_handler_logs_and_posts_its_whole_chain() {
  let capture = LogCapture::default();
  let _guard = capture.install();
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "failing-chain",
    &json!({"cron":"17 * * * *","handler":"failing_chain_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());

  scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap()).await.unwrap();
  scheduler.wait_for_handlers().await;

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "failing-chain"), Some(json!("failed")));

  let chain = "capturing run 35f85aba-5ddb-5fde-a290-b7ba5c2ff001: the synthetic store refused the key [redacted]";
  let text = capture.text();
  let line = text
    .lines()
    .find(|line| line.contains("handler_task_error"))
    .expect("the failed fire is logged");
  assert!(line.contains("ERROR"), "the failure is logged at error level: {line}");
  assert!(line.contains(chain), "the log line holds the whole chain: {line}");
  assert!(!text.contains("synthetic-access-key"), "the log holds no credential value: {text}");

  let events = features.store.load_chat_events_sync(session_id).unwrap();
  let result = events
    .iter()
    .find(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
    .expect("the failed fire posts a handler_result row");
  assert_eq!(result["status"].as_str(), Some(charliebot_core::event_types::HANDLER_STATUS_ERROR));
  assert_eq!(result["message"].as_str(), Some(chain), "the row holds the whole chain");
}

/// A run-now that arrives after the stop began starts no handler: its caller gets the stopping answer, and the run binds
/// no session, since a run that reaches the handler binds the task's session first.
#[tokio::test]
async fn a_run_now_after_the_stop_began_starts_no_handler() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "stopped-run-now",
    &json!({"cron":"17 * * * *","handler":"synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  features.services.startup_stop.cancel();

  let error =
    scheduler.run_now("stopped-run-now").await.err().expect("a run-now at the stop is refused");

  let RunError::Stopping(message) = error else { panic!("the refusal is a stopping run") };
  assert!(message.contains("did not start"), "the caller is told the run did not start: {message}");
  assert!(!scheduler.handler_is_running("stopped-run-now"));
  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  assert!(binding.get("session_id").is_none(), "a refused run binds no session");
}

/// A tick that reaches the stop starts no handler and records no fire, so the occurrence stays due.
#[tokio::test]
async fn a_tick_that_reaches_the_stop_starts_no_handler() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "stopped-sweep",
    &json!({"cron":"17 * * * *","handler":"synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  features.services.startup_stop.cancel();

  scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap()).await.unwrap();

  assert!(!scheduler.handler_is_running("stopped-sweep"));
  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "stopped-sweep"), None);
  let last_run = meta
    .extra
    .get(TASK_SCHEDULE_SLOTS)
    .and_then(|slots| slots.get("stopped-sweep"))
    .and_then(|slot| slot.get(LAST_SCHEDULED_RUN));
  assert_eq!(
    last_run.and_then(Value::as_str),
    Some("2026-01-05T09:16:30+00:00"),
    "a tick at the stop leaves the fire due"
  );
}

/// A `remote_tree_sweep` fire whose runner exits 87 is recorded as failed, and its `handler_result` row carries the
/// exit status and the runner's stderr.
#[tokio::test]
async fn a_failed_remote_tree_sweep_fire_is_recorded_failed_with_the_runner_status() {
  let repo = tempfile::tempdir().expect("a temporary checkout");
  let runner = repo.path().join("dev/remote-run/run.sh");
  std::fs::create_dir_all(runner.parent().expect("the runner has a directory"))
    .expect("the runner directory");
  charliebot_shell_harness::write_executable(
    &runner,
    "#!/usr/bin/env bash\necho 'remote-run: The connectivity check to build-host failed (exit 7).' >&2\nexit 87\n",
  );
  let (home, tasks) = feature_context_with_repo_root(repo.path());
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "remote-tree-sweep",
    &json!({"cron":"17 * * * *","handler":"remote_tree_sweep","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let clock = Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap();

  scheduler.tick_at(clock).await.unwrap();

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  // The fire writes its status before its handler_result row, so the row is the last thing a finished fire writes.
  let events = tokio::time::timeout(Duration::from_secs(5), async {
    loop {
      let events = features.store.load_chat_events_sync(session_id).unwrap();
      if events
        .iter()
        .any(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
      {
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

/// A fire whose handler returns an empty summary is recorded as a success and posts no `handler_result` row to the bound
/// session. The handler receives the task's `handler_args`, or it fails.
#[tokio::test]
async fn an_empty_summary_fire_passes_its_args_and_posts_no_row() {
  let log = LogCapture::default();
  let _log_guard = log.install();
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "silent",
    &json!({"cron":"17 * * * *","handler":"silent_synthetic_handler","handler_args":{"silent":true},"enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let clock = Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap();

  scheduler.tick_at(clock).await.unwrap();

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  // The status is the fire's last write when the summary is empty, so the events read after it is final.
  wait_for_status(&features, session_id, "silent", "success").await;
  let events = features.store.load_chat_events_sync(session_id).unwrap();
  assert!(
    events
      .iter()
      .all(|event| event["type"].as_str() != Some(charliebot_core::event_types::HANDLER_RESULT)),
    "an empty summary posts no handler_result row"
  );
  // The started fire's outcome is in the server log too, with its task and due time.
  let text = log.text();
  let line =
    text.lines().find(|line| line.contains("scheduled_fire_delivered")).unwrap_or_default();
  assert!(line.contains("task=\"silent\"") && line.contains("due=\"2026-01-05T09:17:00"), "{text}");
}

/// A scheduled handler fires while the disk floor refuses every worker run. A handler is no worker run, so no disk check
/// holds it, and its fire records no run.
#[tokio::test]
async fn a_scheduled_handler_fires_while_the_disk_floor_refuses_worker_runs() {
  let (home, tasks, _floor) = feature_context_with_disk_floor(LOW_DISK_FLOOR_GIB);
  let features = Arc::clone(&tasks.features);
  assert_eq!(features.config.get().unwrap().server.min_free_disk_gib, LOW_DISK_FLOOR_GIB);
  let task_path = write_task(
    home.path(),
    "silent",
    &json!({"cron":"17 * * * *","handler":"silent_synthetic_handler","handler_args":{"silent":true},"enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let clock = Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap();

  scheduler.tick_at(clock).await.unwrap();

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  wait_for_status(&features, session_id, "silent", "success").await;
  assert!(
    features.store.list_run_records_sync(session_id).unwrap().is_empty(),
    "a handler fire records no run"
  );
}

/// A run-now of a handler holds the handler's name, so a due fire of that handler is skipped while the run-now runs. The
/// run-now's result is the only one the task records.
#[tokio::test]
async fn a_due_fire_is_skipped_while_a_run_now_of_its_handler_runs() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "gated-run-now",
    &json!({
      "cron":"17 * * * *",
      "handler":"gated_synthetic_handler",
      "handler_args":{"gate":"due-during-run-now"},
      "enabled":true,
      "timezone":"UTC"
    }),
  );
  let scheduler = Arc::new(CronScheduler::new(Arc::clone(&tasks), FireRuns::default()));
  let run_now = tokio::spawn({
    let scheduler = Arc::clone(&scheduler);
    async move { scheduler.run_now("gated-run-now").await }
  });
  tokio::time::timeout(Duration::from_secs(5), gated_handler_started("due-during-run-now"))
    .await
    .expect("the run-now starts its handler");

  // The run-now stored the current time as the task's last scheduled run, so the tick comes an hour on: the next `:17`
  // falls inside that hour, and is due.
  scheduler.tick_at(Utc::now() + chrono::Duration::hours(1)).await.unwrap();
  scheduler.wait_for_ticks().await;

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(
    task_status(&meta, "gated-run-now"),
    Some(json!("running")),
    "a skip leaves the run in flight as the slot's status"
  );
  let events = features.store.load_chat_events_sync(session_id).unwrap();
  let skipped = events
    .iter()
    .filter(|event| {
      event["type"].as_str() == Some(charliebot_core::event_types::SCHEDULED_RUN_SKIPPED)
    })
    .collect::<Vec<_>>();
  assert_eq!(skipped.len(), 1, "{events:?}");
  assert_eq!(skipped[0]["reason"].as_str(), Some("previous handler still running"));
  assert_eq!(handler_result_count(&features, session_id), 0, "the run-now has not finished");

  release_gated_handler("due-during-run-now");
  assert!(run_now.await.unwrap().is_ok(), "the run-now finishes");
  scheduler.wait_for_handlers().await;
  assert_eq!(handler_result_count(&features, session_id), 1, "only the run-now posts a result");
}

/// A host file that still names a handler no feature registers — the leftover of a removed scheduled task — loads
/// as an ordinary task: the snapshot lists it with no error, it binds a session and takes its schedule, and only its
/// own fires fail, each logged `scheduler_task_error` with "Unknown handler", while a working handler's fires
/// succeed.
#[tokio::test]
async fn a_task_naming_a_removed_handler_loads_and_only_its_own_fires_fail() {
  let capture = LogCapture::default();
  let _guard = capture.install();
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let leftover = write_task(
    home.path(),
    "storage-cool",
    &json!({"cron":"17 * * * *","handler":"cool_storage","enabled":true,"timezone":"UTC"}),
  );
  let working = write_task(
    home.path(),
    "working-handler",
    &json!({"cron":"17 * * * *","handler":"synthetic_handler","enabled":true,"timezone":"UTC"}),
  );

  // The loader shows the leftover file as an ordinary task: it is in `tasks`, not `errors`.
  let cfg = features.config.get().unwrap();
  let snapshot = crate::loader::load_snapshot(&features, &cfg).unwrap();
  assert!(snapshot.errors.is_empty(), "{:?}", snapshot.errors);
  assert!(snapshot.tasks.iter().any(|task| task.name == "storage-cool"));

  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap()).await.unwrap();
  scheduler.wait_for_handlers().await;

  // The leftover task bound its session like any other; its fire failed alone.
  let leftover_binding: Value =
    serde_yaml::from_str(&std::fs::read_to_string(&leftover).unwrap()).unwrap();
  assert!(leftover_binding["session_id"].is_string(), "{leftover_binding}");
  let working_binding: Value =
    serde_yaml::from_str(&std::fs::read_to_string(&working).unwrap()).unwrap();
  let working_session = working_binding["session_id"].as_str().unwrap();
  wait_for_status(&features, working_session, "working-handler", "success").await;

  let text = capture.text();
  let line = text
    .lines()
    .find(|line| line.contains("scheduler_task_error") && line.contains("storage-cool"))
    .expect("the leftover task's fire is logged");
  assert!(line.contains("Unknown handler"), "{line}");
  assert!(line.contains("cool_storage"), "{line}");
}

/// A handler slot still `running` at the server start belongs to a run that a crash cut off: it becomes `failed` with
/// one row and one wake, and a second start adds none. A cut backup alone also DMs the host owner, once, and a DM that
/// cannot be sent changes none of the rest.
#[tokio::test]
async fn a_run_cut_off_by_a_crash_is_recorded_failed_once() {
  for (handler, sender_fails, dms) in
    [("synthetic_handler", false, 0), ("backup", false, 1), ("backup", true, 1)]
  {
    let (home, tasks) = feature_context();
    let features = Arc::clone(&tasks.features);
    let turns = record_turns(&tasks);
    let task_path = write_task(
      home.path(),
      "cut-sweep",
      &json!({"cron":"17 * * * *","handler":handler,"enabled":true,"timezone":"UTC"}),
    );
    if sender_fails {
      std::fs::write(home.path().join(OWNER_DM_FAILS_FILE), "").unwrap();
    }
    let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
    scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 9, 10, 0).unwrap()).await.unwrap();
    let binding: Value =
      serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
    let session_id = binding["session_id"].as_str().unwrap();
    features
      .store
      .update_slot_entry_fields(
        session_id,
        "cron",
        TASK_SCHEDULE_SLOTS,
        "cut-sweep",
        json!({LAST_RUN_STATUS: "running", LAST_SCHEDULED_RUN: "2026-01-05T09:17:00+00:00"})
          .as_object()
          .unwrap()
          .clone(),
      )
      .await
      .unwrap();
    assert!(!features.store.get_session(session_id).await.unwrap().unwrap().has_unread);

    for _ in 0..2 {
      CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).fail_cut_handler_runs().await;
      // The DM is sent on a task of its own.
      tokio::task::yield_now().await;
    }

    let meta = features.store.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(task_status(&meta, "cut-sweep"), Some(json!("failed")));
    assert!(meta.has_unread, "handler = {handler}");
    let events = features.store.load_chat_events_sync(session_id).unwrap();
    let rows = events
      .iter()
      .filter(|event| event["type"].as_str() == Some(charliebot_core::event_types::ASSISTANT_ERROR))
      .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1, "{events:?}");
    let text = rows[0]["content"].as_str().unwrap();
    assert!(text.contains("cut-sweep") && text.contains("2026-01-05T09:17:00+00:00"), "{text}");
    let wakes = turns.turns();
    assert_eq!(wakes.len(), 1, "handler = {handler}: one wake for the cut run");
    assert_eq!(wakes[0].session_id, session_id);
    assert!(wakes[0].input_ids[0].starts_with("cut-run:cut-sweep:"));
    assert_eq!(
      wakes[0].contents.as_slice(),
      [text],
      "the wake names the task, the time and the error"
    );
    assert_eq!(handler_result_count(&features, session_id), 0, "the job is not run again");
    let sent = owner_dms(home.path());
    assert_eq!(sent.len(), dms, "handler = {handler}: {sent:?}");
    assert!(sent.iter().all(|dm| dm.contains("2026-01-05T09:17:00+00:00")), "{sent:?}");

    // A later run that is cut off too, with no success between, has the same cause.
    features
      .store
      .update_slot_entry_fields(
        session_id,
        "cron",
        TASK_SCHEDULE_SLOTS,
        "cut-sweep",
        json!({LAST_RUN_STATUS: "running", LAST_SCHEDULED_RUN: "2026-01-05T10:17:00+00:00"})
          .as_object()
          .unwrap()
          .clone(),
      )
      .await
      .unwrap();
    CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).fail_cut_handler_runs().await;
    assert_eq!(turns.turns().len(), 1, "handler = {handler}: a repeat cut run starts no turn");
  }
}

/// The bound session id that a task file names.
fn bound_session(task_path: &Path) -> String {
  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(task_path).unwrap()).unwrap();
  binding["session_id"].as_str().unwrap().to_string()
}

/// Write the text that `scripted_failure_synthetic_handler` fails with; an empty text makes it succeed.
fn script_failure(home: &Path, text: &str) {
  std::fs::write(home.join(SCRIPTED_FAILURE_FILE), text).unwrap();
}

/// Tick at `at` and wait for the handler fire it starts.
async fn fire_at(scheduler: &CronScheduler, at: DateTime<Utc>) {
  scheduler.tick_at(at).await.unwrap();
  scheduler.wait_for_handlers().await;
}

/// A failing handler wakes its bound session with one input that names the task, the fire time and the error. A second
/// fire with the same cause, with only a time and a size changed, posts its row and starts no turn. A different cause
/// wakes it again, and a cause that already woke in the episode stays quiet when it returns.
#[tokio::test]
async fn a_failing_handler_wakes_its_session_once_per_cause() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let turns = record_turns(&tasks);
  script_failure(home.path(), "the synthetic store failed at 09:17:31: 1234 bytes are left");
  let task_path = write_task(
    home.path(),
    "scripted-sweep",
    &json!({"cron":"17 * * * *","handler":"scripted_failure_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let at = |hour| Utc.with_ymd_and_hms(2026, 1, 5, hour, 17, 30).unwrap();

  fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 9, 10, 0).unwrap()).await;
  fire_at(&scheduler, at(9)).await;

  let session_id = bound_session(&task_path);
  let meta = features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "scripted-sweep"), Some(json!("failed")));
  let wakes = turns.turns();
  assert_eq!(wakes.len(), 1, "the first failure starts one turn");
  assert_eq!(wakes[0].session_id, session_id);
  assert!(wakes[0].input_ids[0].starts_with("handler-failure:scripted-sweep:"));
  assert_eq!(wakes[0].contents.len(), 1);
  let wake = &wakes[0].contents[0];
  assert!(wake.contains("scripted-sweep"), "{wake}");
  assert!(wake.contains("2026-01-05T09:17:00+00:00"), "{wake}");
  assert!(wake.contains("the synthetic store failed"), "{wake}");

  script_failure(home.path(), "the synthetic store failed at 10:17:31: 9876 bytes are left");
  fire_at(&scheduler, at(10)).await;
  assert_eq!(turns.turns().len(), 1, "the same cause starts no second turn");
  assert_eq!(
    handler_result_count(&features, &session_id),
    2,
    "the repeat failure still posts its row"
  );

  script_failure(home.path(), "the synthetic repository refused the key");
  fire_at(&scheduler, at(11)).await;
  assert_eq!(turns.turns().len(), 2, "a different cause wakes the session again");

  script_failure(home.path(), "the synthetic store failed at 12:17:31: 42 bytes are left");
  fire_at(&scheduler, at(12)).await;
  assert_eq!(turns.turns().len(), 2, "a cause that already woke stays quiet in this episode");
}

/// A successful run ends the failure episode: the same cause after it wakes the session again.
#[tokio::test]
async fn a_success_ends_the_failure_episode() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let turns = record_turns(&tasks);
  let failure = "the synthetic store failed at 09:17:31: 1234 bytes are left";
  script_failure(home.path(), failure);
  let task_path = write_task(
    home.path(),
    "scripted-sweep",
    &json!({"cron":"17 * * * *","handler":"scripted_failure_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let at = |hour| Utc.with_ymd_and_hms(2026, 1, 5, hour, 17, 30).unwrap();

  fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 9, 10, 0).unwrap()).await;
  fire_at(&scheduler, at(9)).await;
  assert_eq!(turns.turns().len(), 1);

  script_failure(home.path(), "");
  fire_at(&scheduler, at(10)).await;
  let session_id = bound_session(&task_path);
  let meta = features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "scripted-sweep"), Some(json!("success")));
  assert_eq!(turns.turns().len(), 1, "a successful run starts no turn");

  script_failure(home.path(), failure);
  fire_at(&scheduler, at(11)).await;
  assert_eq!(turns.turns().len(), 2, "the same cause after a success wakes the session again");
}

/// The rule holds across a server restart: a second failure with the same cause after a restart starts no turn.
#[tokio::test]
async fn a_restart_between_two_failures_starts_no_second_turn() {
  let (home, session_id) = {
    let (home, tasks) = feature_context();
    let turns = record_turns(&tasks);
    script_failure(home.path(), "the synthetic store failed at 09:17:31: 1234 bytes are left");
    let task_path = write_task(
      home.path(),
      "scripted-sweep",
      &json!({"cron":"17 * * * *","handler":"scripted_failure_synthetic_handler","enabled":true,"timezone":"UTC"}),
    );
    let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
    fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 9, 10, 0).unwrap()).await;
    fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap()).await;
    assert_eq!(turns.turns().len(), 1);
    (home, bound_session(&task_path))
  };

  let (home, tasks) = feature_context_on_home(home, &DiskFloor::default());
  let features = Arc::clone(&tasks.features);
  let turns = record_turns(&tasks);
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  script_failure(home.path(), "the synthetic store failed at 10:17:31: 9876 bytes are left");
  fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 10, 17, 30).unwrap()).await;

  assert_eq!(turns.turns().len(), 0, "the cause already woke before the restart");
  let meta = features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(task_status(&meta, "scripted-sweep"), Some(json!("failed")));
  assert_eq!(
    handler_result_count(&features, &session_id),
    2,
    "the failure after the restart still posts its row"
  );
}

/// The wake through the real execution adapter: the failing handler's input launches a stub backend process in the bound
/// session, and the turn ends successfully. A repeat of the failure launches no second turn.
#[ignore = "integration"]
#[tokio::test]
async fn a_failing_handler_runs_one_turn_on_a_stub_backend() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  script_failure(home.path(), "the synthetic store refused the key");
  let task_path = write_task(
    home.path(),
    "scripted-sweep",
    &json!({"cron":"17 * * * *","handler":"scripted_failure_synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 9, 10, 0).unwrap()).await;
  fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 9, 17, 30).unwrap()).await;
  let session_id = bound_session(&task_path);

  let (run_id, outcome) = tokio::time::timeout(Duration::from_secs(30), async {
    loop {
      if let Some(run) = features.store.list_run_records_sync(&session_id).unwrap().first() {
        let facts = features.store.node_state(&session_id).unwrap();
        if let Some(outcome) = facts.runs.terminal_outcome(&run.id).unwrap() {
          return (run.id.clone(), outcome);
        }
      }
      tokio::time::sleep(Duration::from_millis(20)).await;
    }
  })
  .await
  .expect("the stub turn ends");
  let ended = features.store.read_run_sync(&session_id, &run_id).unwrap().unwrap();
  assert_eq!(outcome, RunOutcomeKind::Success, "the turn's recorded end: {ended:?}");

  fire_at(&scheduler, Utc.with_ymd_and_hms(2026, 1, 5, 10, 17, 30).unwrap()).await;
  let runs = features.store.list_run_records_sync(&session_id).unwrap();
  assert_eq!(runs.len(), 1, "the same cause launches no second turn");
  assert_eq!(runs[0].input_event_ids.len(), 1);
  assert!(runs[0].input_event_ids[0].starts_with("handler-failure:scripted-sweep:"));
}
