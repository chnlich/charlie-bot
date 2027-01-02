use axum::http::StatusCode;
use charliebot_core::event_types;
use charliebot_core::git::worktree_add_new_branch_args;
use charliebot_core::test_support::LogCapture;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{
  LAST_RUN_STATUS, LAST_SCHEDULED_CRON, LAST_SCHEDULED_RUN, SCHEDULED_TASK, SessionMetadata,
  SessionStatus, TASK_SCHEDULE_SLOTS, TaskProfile, UtcDateTime,
};
use charliebot_store::run_records::{
  HostBoot, RunDisplayState, RunKind, RunOutcome, RunOutcomeKind, RunRecord,
};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::git::git_worktree_dir_name;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tempfile::TempDir;

use super::{CronScheduler, RunError};
use crate::checkout_freshness::tests::{advance_origin, checkout_head, origin_and_checkout};
use crate::config::{ScheduledTaskConfig, StepConfig, TaskMode};
use crate::fire_runs::FireRuns;
use crate::fire_timing::TickTiming;
use crate::test_support::pending_inputs;
use crate::test_support::{
  AUTO_POOL_ID, FakeGit, GIT_PROGRAM_LOCK, LOW_DISK_FLOOR_GIB, auto_manager, bound_round_leaf,
  feature_context, feature_context_on_home, feature_context_with_auto,
  feature_context_with_disk_floor, feature_context_with_login_hosts, host_probe_count,
  install_execution, keyed_child_manager, keyed_manager, manager, release_blocking_handler,
  repo_root, set_host_login, write_prompted_task, write_task,
};
use charliebot_services::hooks::HostLogin;
use charliebot_tasks::recovery;
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_tasks::test_support::process_guard::ProcessGroupGuard;
use charliebot_tasks::test_support::recovery_support::{settle_until, task_spec_markdown};

/// One task's value under `key` in the session's schedule slots.
fn task_slot(meta: &SessionMetadata, task_name: &str, key: &str) -> Option<Value> {
  meta.extra.get(TASK_SCHEDULE_SLOTS)?.get(task_name)?.get(key).cloned()
}

/// The path form the backend gate reports when a fixture happens to sit below the repository root.
fn reported_path(path: &Path) -> String {
  let repo = repo_root();
  path.strip_prefix(&repo).unwrap_or(path).display().to_string()
}

/// Seed one task's entry in a session's schedule slots, through the write the scheduler itself makes.
async fn seed_task_slot(
  features: &FeatureContext,
  session_id: &str,
  task_name: &str,
  values: Value,
) {
  let values = values.as_object().cloned().expect("a seeded task slot is an object");
  features
    .store
    .update_slot_entry_fields(session_id, "cron", TASK_SCHEDULE_SLOTS, task_name, values)
    .await
    .unwrap();
}

/// Write session-level keys that the store does not register into a session's metadata file. The scheduler must
/// ignore them, so the tests seed them this way.
fn write_legacy_session_slots(
  features: &FeatureContext,
  session_id: &str,
  legacy: &[(&str, Value)],
) {
  let path = features.store.metadata_path(session_id);
  let mut meta: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  for (key, value) in legacy {
    meta[*key] = value.clone();
  }
  std::fs::write(&path, serde_json::to_string(&meta).unwrap()).unwrap();
}

#[tokio::test]
async fn tick_binds_disabled_tasks_without_projects_once_and_reuses_the_stable_node() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = write_task(
    home.path(),
    "synthetic-task",
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":false}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let enabled_path = write_task(
    home.path(),
    "synthetic-enabled-task",
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":true}),
  );

  scheduler.tick().await.unwrap();
  let first: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  let first_id = first["session_id"].as_str().unwrap().to_string();
  let first_node = features.store.get_session(&first_id).await.unwrap().unwrap();
  assert_eq!(first_node.extra.get(SCHEDULED_TASK), Some(&Value::Null));
  assert_eq!(first_node.group, None);
  assert_eq!(features.store.task_state(&first_id).unwrap(), "open");
  let enabled: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&enabled_path).unwrap()).unwrap();
  let enabled_id = enabled["session_id"].as_str().unwrap();
  let enabled_node = features.store.get_session(enabled_id).await.unwrap().unwrap();
  assert_eq!(enabled_node.name, "synthetic-enabled-task");
  assert_eq!(enabled_node.group, None);

  scheduler.tick().await.unwrap();
  let bound: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  assert_eq!(bound["session_id"].as_str(), Some(first_id.as_str()));
  let scheduled = features.store.list_sessions(None, None, Some(true)).unwrap();
  assert!(scheduled.rows.is_empty());

  std::fs::remove_file(&path).unwrap();
  let recreated = write_task(
    home.path(),
    "synthetic-task",
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":false}),
  );
  scheduler.tick().await.unwrap();
  let rebound: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(recreated).unwrap()).unwrap();
  assert_eq!(rebound["session_id"].as_str(), Some(first_id.as_str()));
}

/// A file-based task in `mode: master` with no `session_id` loads, and one
/// tick auto-binds it: the scheduler creates the manager session on the ordinary new-session backend, leaves it
/// ungrouped, and writes its id back into the host file.
#[tokio::test]
async fn tick_binds_task_with_mode_and_no_session_id_after_one_tick() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = write_prompted_task(
    home.path(),
    "proactive-agent",
    &json!({"cron":"0 7 * * *","mode":"master"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick().await.unwrap();

  let bound: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  let session_id = bound["session_id"].as_str().expect("the task has a session_id after one tick");
  assert!(!session_id.is_empty());
  let node =
    features.store.get_session(session_id).await.unwrap().expect("the bound session exists");
  assert_eq!(node.profile, TaskProfile::Manager);
  let expected_backend = features.config.get().unwrap().backends.new_session_backend().unwrap();
  assert_eq!(node.backend, expected_backend);
  assert_eq!(node.group.as_deref(), None);
  assert_eq!(features.store.task_state(session_id).unwrap(), "open");

  // A second tick reuses the written binding instead of creating another node.
  scheduler.tick().await.unwrap();
  let rebound: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  assert_eq!(rebound["session_id"].as_str(), Some(session_id));
}

/// A file-based task carrying `session_id: ""` loads as unbound, and one tick
/// auto-binds it: the empty value is dropped so the node is created and the
/// written binding replaces it in the host file.
#[tokio::test]
async fn tick_binds_task_with_empty_session_id_after_one_tick() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = write_prompted_task(
    home.path(),
    "proactive-agent",
    &json!({"cron":"0 7 * * *","mode":"master","session_id":""}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick().await.unwrap();

  let bound: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  let session_id = bound["session_id"].as_str().expect("the task has a session_id after one tick");
  assert!(!session_id.is_empty());
  let node =
    features.store.get_session(session_id).await.unwrap().expect("the bound session exists");
  assert_eq!(node.profile, TaskProfile::Manager);
  assert_eq!(node.group.as_deref(), None);
  assert_eq!(features.store.task_state(session_id).unwrap(), "open");

  // A second tick reuses the written binding instead of creating another node.
  scheduler.tick().await.unwrap();
  let rebound: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  assert_eq!(rebound["session_id"].as_str(), Some(session_id));
}

#[tokio::test]
async fn scheduler_tick_runs_handlers_and_updates_the_shared_session_views() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = write_task(
    home.path(),
    "synthetic-handler",
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":false}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());

  // Both ticks run at 08:00:30 of the task's default timezone on a fixed date. No wall clock then decides
  // whether the first tick fires the 0 8 * * * occurrence.
  let clock = due_clock();
  scheduler.tick_at(clock).await.unwrap();
  let mut binding: Value = serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  binding["enabled"] = json!(true);
  std::fs::write(&path, crate::yaml::dump(&binding).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  seed_task_slot(
    &features,
    session_id,
    "synthetic-handler",
    json!({LAST_SCHEDULED_RUN: "2026-01-01T03:00:00+00:00"}),
  )
  .await;

  scheduler.tick_at(clock).await.unwrap();
  scheduler.wait_for_handlers().await;

  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "synthetic-handler", LAST_RUN_STATUS), Some(json!("success")));
  assert!(task_slot(&meta, "synthetic-handler", LAST_SCHEDULED_RUN).is_some());
  let events = features.store.load_chat_events_sync(session_id).unwrap();
  assert!(
    events
      .iter()
      .any(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
  );
  assert_eq!(meta.archive_offset, 0);
  let live = features.store.load_chat_events_shared_sync(session_id).unwrap();
  assert_eq!(features.store.events_to_messages_shared(&live).unwrap().len(), 1);
  assert!(features.store.child_ids(session_id).unwrap().is_empty());
}

/// 08:00:30 of a fixed date in the task's default timezone: the minute of a `0 8 * * *` task, once the task is due.
fn due_clock() -> DateTime<Utc> {
  let clock_timezone = charliebot_core::instance_zone::current().parse::<Tz>().unwrap();
  NaiveDate::from_ymd_opt(2026, 1, 5)
    .unwrap()
    .and_hms_opt(8, 0, 30)
    .unwrap()
    .and_local_timezone(clock_timezone)
    .single()
    .unwrap()
    .with_timezone(&Utc)
}

/// Writes a master-mode task that sends `prompt` at 08:00 and binds it with one tick, then enables it and seeds its last
/// scheduled run to 2026-01-01T03:00Z, so the next tick at the due minute is the 08:00 fire. Returns the bound session's id.
async fn bind_prompt_task(
  home: &Path,
  tasks: &Arc<TaskRuntime>,
  name: &str,
  prompt: &Path,
) -> String {
  let features = Arc::clone(&tasks.features);
  install_execution(tasks).await;
  let body = json!({"cron": "0 8 * * *", "mode": "master", "prompt_file": prompt.display().to_string(), "enabled": false});
  let path = write_task(home, name, &body);
  let scheduler = CronScheduler::new(Arc::clone(tasks), FireRuns::default());
  scheduler.tick_at(due_clock()).await.unwrap();
  let mut binding: Value = serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  binding["enabled"] = json!(true);
  std::fs::write(&path, crate::yaml::dump(&binding).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap().to_string();
  seed_task_slot(
    &features,
    &session_id,
    name,
    json!({LAST_SCHEDULED_RUN: "2026-01-01T03:00:00+00:00"}),
  )
  .await;
  session_id
}

/// Writes a master-mode task that sends `prompt` at 08:00, binds it with one tick, then ticks at its due minute with
/// the task enabled. Returns the bound session's id.
async fn fire_prompt_task_at_due_minute(
  home: &Path,
  tasks: &Arc<TaskRuntime>,
  name: &str,
  prompt: &Path,
) -> String {
  let session_id = bind_prompt_task(home, tasks, name, prompt).await;
  CronScheduler::new(Arc::clone(tasks), FireRuns::default()).tick_at(due_clock()).await.unwrap();
  session_id
}

/// A prompt fire that admitted and dispatched its trigger input, then lost its slot write in a restart: the slot is as it
/// was before the fire. The rebuilt scheduler ticks in the same minute. The occurrence is recorded as delivered, with no
/// skip event and no second trigger input.
#[tokio::test]
async fn a_restart_between_a_prompt_fire_and_its_slot_write_records_the_fire_delivered() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let prompt = home.path().join("restart-prompt.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();
  let session_id = bind_prompt_task(home.path(), &tasks, "restart-task", &prompt).await;

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(due_clock()).await.unwrap();
  seed_task_slot(
    &features,
    &session_id,
    "restart-task",
    json!({LAST_SCHEDULED_RUN: "2026-01-01T03:00:00+00:00", LAST_RUN_STATUS: null}),
  )
  .await;

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(due_clock()).await.unwrap();

  let skips = skipped_events(&features, &session_id);
  assert!(skips.is_empty(), "{skips:?}");
  let meta = features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "restart-task", LAST_RUN_STATUS), Some(json!("delivered")));
  let events = features.store.load_chat_events_sync(&session_id).unwrap();
  let triggers = events
    .iter()
    .filter(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
    .count();
  assert_eq!(triggers, 1, "the occurrence is admitted once");
}

/// A worker-mode prompt fire whose trigger input was claimed and finished by its manager turn after starting a worker
/// round, while the slot write was lost in a restart: the rebuilt scheduler still records the occurrence as delivered,
/// with no skip event behind its own running round.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_between_a_prompt_fire_and_its_slot_write_with_a_finished_turn_and_live_round_records_delivered()
 {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "restart-worker-node").await.unwrap();
  write_prompted_task(
    home.path(),
    "restart-worker-task",
    &json!({
      "cron": "0 8 * * *", "mode": "worker", "enabled": true,
      "timezone": charliebot_core::instance_zone::current(), "session_id": node.id,
    }),
  );
  seed_task_slot(
    &features,
    &node.id,
    "restart-worker-task",
    json!({LAST_SCHEDULED_RUN: "2026-01-01T03:00:00+00:00"}),
  )
  .await;

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(due_clock()).await.unwrap();
  let input_id = "cron:restart-worker-task:2026-01-01T08:00:00-08:00";
  let turn_id = charliebot_store::control_events::stable_run_id(&node.id, "restart-worker-turn");
  let turn = RunRecord {
    charliebot_home: None,
    id: turn_id.clone(),
    session_id: node.id.clone(),
    kind: RunKind::ManagerTurn,
    input_event_ids: vec![input_id.to_string()],
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("synthetic".to_string()),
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
  {
    let guard = features.store.control_lock().await;
    features.store.register_run_locked(&guard, &node.id, turn, None).await.unwrap();
  }
  tasks
    .dispatch
    .finish_run(&node.id, &turn_id, RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  let (status, body) =
    crate::test_support::bound_delegate(&tasks, &node.id, "restart-worker-task", "").await;
  assert_eq!(status, StatusCode::OK, "{body}");

  seed_task_slot(
    &features,
    &node.id,
    "restart-worker-task",
    json!({LAST_SCHEDULED_RUN: "2026-01-01T03:00:00+00:00", LAST_RUN_STATUS: null}),
  )
  .await;

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(due_clock()).await.unwrap();

  let skips = skipped_events(&features, &node.id);
  assert!(skips.is_empty(), "{skips:?}");
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "restart-worker-task", LAST_RUN_STATUS), Some(json!("delivered")));
}

/// The content of each error the bound session has been posted, in order.
fn posted_errors(features: &FeatureContext, session_id: &str) -> Vec<String> {
  features
    .store
    .load_chat_events_sync(session_id)
    .unwrap()
    .iter()
    .filter(|event| event["type"].as_str() == Some(event_types::ASSISTANT_ERROR))
    .filter_map(|event| event["content"].as_str().map(str::to_string))
    .collect()
}

/// A due fire whose prompt file holds a hardcoded backend choice is refused: the task records failed, the bound session
/// is told the file and line, and no trigger input is queued.
#[tokio::test]
async fn a_due_fire_whose_prompt_file_holds_a_backend_literal_is_refused_and_queues_no_input() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let prompt = home.path().join("literal-prompt.md");
  std::fs::write(&prompt, "Review the diff on claude-opus-5-5.\n").unwrap();

  let session_id =
    fire_prompt_task_at_due_minute(home.path(), &tasks, "literal-task", &prompt).await;

  let meta = features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "literal-task", LAST_RUN_STATUS), Some(json!("failed")));
  let errors = posted_errors(&features, &session_id);
  let expected = format!("{}:1 model-id claude-opus-5-5", reported_path(&prompt));
  assert!(errors.iter().any(|error| error.contains(&expected)), "{errors:?}");
  let events = features.store.load_chat_events_sync(&session_id).unwrap();
  assert!(
    !events.iter().any(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
  );
}

/// A due fire whose prompt file is clean runs: its trigger input is queued to the bound session and nothing is refused.
#[tokio::test]
async fn a_due_fire_whose_prompt_file_is_clean_queues_its_trigger() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let prompt = home.path().join("clean-prompt.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();

  let session_id = fire_prompt_task_at_due_minute(home.path(), &tasks, "clean-task", &prompt).await;

  assert!(posted_errors(&features, &session_id).iter().all(|error| !error.contains("hardcoded")));
  let events = features.store.load_chat_events_sync(&session_id).unwrap();
  assert!(
    events.iter().any(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
  );
}

/// A prompt fire decided over a minute after its due time names its delay and cause in the trigger input the session
/// receives, and in the server log line that writes its outcome. The harness has no dispatch executor, so the input is
/// admitted and its line is deferred.
#[tokio::test]
async fn a_prompt_fire_admitted_over_a_minute_late_names_its_delay_and_cause_in_the_session_and_the_log()
 {
  let log = LogCapture::default();
  let _log_guard = log.install();
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let prompt = home.path().join("late-prompt.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();
  let session_id = bind_prompt_task(home.path(), &tasks, "late-task", &prompt).await;

  // The fire is due at 08:00 of the test day in the instance zone: the first minute after the last run seeded one minute
  // before it. Its tick was due to wake one second after that minute and woke 76 s after it: 75 s of runtime lag.
  let due = due_clock() - chrono::Duration::seconds(30);
  seed_task_slot(
    &features,
    &session_id,
    "late-task",
    json!({LAST_SCHEDULED_RUN: (due - chrono::Duration::minutes(1)).to_rfc3339()}),
  )
  .await;
  let timing =
    TickTiming::new(due + chrono::Duration::seconds(1), due + chrono::Duration::seconds(76), None);
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick_timed(timing).await.unwrap();
  scheduler.wait_for_ticks().await;

  let text = log.text();
  let line = text
    .lines()
    .find(|line| line.contains("scheduled_fire_") && line.contains("task=\"late-task\""))
    .unwrap_or_default();
  assert!(line.contains("cause=\"runtime lag\""), "{text}");
  let events = features.store.load_chat_events_sync(&session_id).unwrap();
  let trigger = events
    .iter()
    .find(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
    .and_then(|event| event["content"].as_str())
    .unwrap_or_default();
  assert!(
    trigger.ends_with(
      "This fire was delivered 76 s after its due time; its largest cause was runtime lag (75 s)."
    ),
    "the session message names the delay and cause: {trigger}"
  );
}

/// A handler fire whose work blocks does not hold up a prompt fire due in the same minute: the tick decides and delivers the
/// prompt fire before it returns, while the handler still runs. The handler is released once the delivery is read.
#[tokio::test]
async fn a_blocked_handler_fire_does_not_hold_up_a_prompt_fire_due_in_the_same_tick() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let prompt = home.path().join("same-tick-prompt.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();
  let handler_path = write_task(
    home.path(),
    "a-blocked-handler",
    &json!({"cron": "0 8 * * *", "handler": "blocking_synthetic_handler", "enabled": false}),
  );
  let prompt_session = bind_prompt_task(home.path(), &tasks, "b-prompt", &prompt).await;

  let mut handler_binding: Value =
    serde_yaml::from_str(&std::fs::read_to_string(&handler_path).unwrap()).unwrap();
  handler_binding["enabled"] = json!(true);
  std::fs::write(&handler_path, crate::yaml::dump(&handler_binding).unwrap()).unwrap();
  let handler_session = handler_binding["session_id"].as_str().unwrap().to_string();
  seed_task_slot(
    &features,
    &handler_session,
    "a-blocked-handler",
    json!({LAST_SCHEDULED_RUN: "2026-01-01T03:00:00+00:00"}),
  )
  .await;

  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  // The timeout bounds a tick that waits on the blocked handler: such a tick fails here rather than never returning.
  tokio::time::timeout(std::time::Duration::from_secs(5), scheduler.tick_at(due_clock()))
    .await
    .expect("the tick returns while the handler fire is blocked")
    .unwrap();

  assert!(scheduler.handler_is_running("a-blocked-handler"), "the handler fire is still blocked");
  let prompt_meta = features.store.get_session(&prompt_session).await.unwrap().unwrap();
  assert_eq!(task_slot(&prompt_meta, "b-prompt", LAST_RUN_STATUS), Some(json!("delivered")));
  let events = features.store.load_chat_events_sync(&prompt_session).unwrap();
  assert!(
    events.iter().any(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
  );

  release_blocking_handler();
  scheduler.wait_for_handlers().await;
  let handler_meta = features.store.get_session(&handler_session).await.unwrap().unwrap();
  assert_eq!(
    task_slot(&handler_meta, "a-blocked-handler", LAST_RUN_STATUS),
    Some(json!("success"))
  );
}

/// A task's tick work that panics does not stop the next tick: that tick reaps the panic, and another task's due fire is
/// still decided and delivered.
#[tokio::test]
async fn a_panicked_tick_work_does_not_stop_the_next_tick_from_delivering_a_due_fire() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let prompt = home.path().join("after-panic-prompt.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();
  let prompt_session = bind_prompt_task(home.path(), &tasks, "b-prompt", &prompt).await;

  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  assert!(scheduler.fire_runs.start_tick("a-panics".to_string(), "wake".to_string(), async {
    panic!("the tick work panics")
  }));
  while !scheduler.fire_runs.all_finished() {
    tokio::task::yield_now().await;
  }

  scheduler.tick_at(due_clock()).await.unwrap();

  let prompt_meta = features.store.get_session(&prompt_session).await.unwrap().unwrap();
  assert_eq!(task_slot(&prompt_meta, "b-prompt", LAST_RUN_STATUS), Some(json!("delivered")));
}

/// A handler fire decided over a minute after its due time writes its delivered line with the delay and its cause, and
/// its result row names them after the handler's summary.
#[tokio::test]
async fn a_handler_fire_delivered_over_a_minute_late_names_its_delay_and_cause_in_the_row_and_the_log()
 {
  let log = LogCapture::default();
  let _log_guard = log.install();
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_path = write_task(
    home.path(),
    "late-handler",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "enabled": true, "timezone": "UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  // The first tick binds the task before it is due. The seeded last run makes the 08:00 fire due at the next tick.
  scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 7, 0, 0).unwrap()).await.unwrap();
  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(&task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap().to_string();
  seed_task_slot(
    &features,
    &session_id,
    "late-handler",
    json!({LAST_SCHEDULED_RUN: "2026-01-05T07:00:00+00:00"}),
  )
  .await;

  // The 08:00 fire's tick was due to wake at 08:00:01 and woke at 08:01:16: 75 s of runtime lag.
  let due = Utc.with_ymd_and_hms(2026, 1, 5, 8, 0, 0).unwrap();
  let timing =
    TickTiming::new(due + chrono::Duration::seconds(1), due + chrono::Duration::seconds(76), None);
  scheduler.tick_timed(timing).await.unwrap();
  scheduler.wait_for_ticks().await;
  scheduler.wait_for_handlers().await;

  let text = log.text();
  let line = text
    .lines()
    .find(|line| {
      line.contains("scheduled_fire_delivered") && line.contains("task=\"late-handler\"")
    })
    .unwrap_or_default();
  assert!(line.contains("cause=\"runtime lag\""), "{text}");
  assert!(line.contains("runtime_lag_ms=75000"), "{text}");
  let events = features.store.load_chat_events_sync(&session_id).unwrap();
  let row = events
    .iter()
    .find(|event| event["type"].as_str() == Some(event_types::HANDLER_RESULT))
    .and_then(|event| event["message"].as_str())
    .unwrap_or_default();
  assert!(
    row.ends_with(
      "This fire was delivered 76 s after its due time; its largest cause was runtime lag (75 s)."
    ),
    "the result row names the delay and cause: {row}"
  );
}

/// A hardcoded backend choice in the profile's machinery does not refuse a due fire whose own prompt file is clean:
/// the fire's trigger input is queued and nothing is refused.
#[tokio::test]
async fn a_due_fire_runs_despite_a_backend_literal_in_the_profile_machinery() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  std::fs::create_dir_all(home.path().join("scripts")).unwrap();
  std::fs::write(home.path().join("scripts/run.sh"), "echo start\nmodel=claude-opus-5-5\n")
    .unwrap();
  let prompt = home.path().join("clean-prompt.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();

  let session_id =
    fire_prompt_task_at_due_minute(home.path(), &tasks, "machinery-task", &prompt).await;

  let meta = features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "machinery-task", LAST_RUN_STATUS), Some(json!("delivered")));
  assert!(posted_errors(&features, &session_id).iter().all(|error| !error.contains("hardcoded")));
  let events = features.store.load_chat_events_sync(&session_id).unwrap();
  assert!(
    events.iter().any(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
  );
}

/// A hardcoded backend choice in a memory entry does not refuse a due fire whose own prompt file is clean, as one in
/// the profile's machinery does not.
#[tokio::test]
async fn a_due_fire_runs_despite_a_backend_literal_in_a_memory_entry() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let entry = home.path().join("memory/entries/integrations/gateway.md");
  std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
  std::fs::write(&entry, "Route calls through claude-opus-5-5.\n").unwrap();
  let prompt = home.path().join("clean-prompt.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();

  let session_id =
    fire_prompt_task_at_due_minute(home.path(), &tasks, "memory-task", &prompt).await;

  let meta = features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "memory-task", LAST_RUN_STATUS), Some(json!("delivered")));
  assert!(posted_errors(&features, &session_id).iter().all(|error| !error.contains("hardcoded")));
  let events = features.store.load_chat_events_sync(&session_id).unwrap();
  assert!(
    events.iter().any(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
  );
}

/// A due fire of a handler task runs despite a hardcoded backend choice in the profile's machinery: the task names
/// no prompt file, so the fire-time check has nothing to read.
#[tokio::test]
async fn a_due_fire_of_a_handler_task_runs_despite_a_machinery_literal() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  std::fs::create_dir_all(home.path().join("scripts")).unwrap();
  std::fs::write(home.path().join("scripts/run.sh"), "echo start\nmodel=claude-opus-5-5\n")
    .unwrap();
  let task_path = write_task(
    home.path(),
    "literal-handler",
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":true,"timezone":"UTC"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());

  scheduler.tick_at(Utc.with_ymd_and_hms(2026, 1, 5, 8, 0, 30).unwrap()).await.unwrap();
  scheduler.wait_for_handlers().await;

  let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(&task_path).unwrap()).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  assert_eq!(handler_results(&features, session_id), 1, "the handler fire ran");
  let meta = features.store.get_session(session_id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "literal-handler", LAST_RUN_STATUS), Some(json!("success")));
}

/// A hardcoded backend choice in a step's prompt file refuses that task's due fire: the task records failed, the
/// bound session is told the file and line, and no step round starts.
#[tokio::test]
async fn a_due_fire_is_refused_by_a_backend_literal_in_a_step_prompt_file() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "literal-steps-node").await.unwrap();
  let step_prompt = home.path().join("literal-step.md");
  std::fs::write(&step_prompt, task_spec_markdown("Review the diff on claude-opus-5-5.")).unwrap();
  write_task(
    home.path(),
    "literal-steps",
    &json!({
      "cron": "* * * * *", "mode": "worker", "enabled": true, "timezone": "UTC",
      "session_id": node.id,
      "steps": [{"name": "work", "prompt_file": step_prompt.display().to_string()}],
    }),
  );

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(utc_at(1, 30)).await.unwrap();

  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "literal-steps", LAST_RUN_STATUS), Some(json!("failed")));
  let errors = posted_errors(&features, &node.id);
  let expected = format!("{}:1 model-id claude-opus-5-5", reported_path(&step_prompt));
  assert!(errors.iter().any(|error| error.contains(&expected)), "{errors:?}");
  assert!(features.store.child_ids(&node.id).unwrap().is_empty(), "no step round started");
}

/// A hardcoded backend choice in one task's prompt file refuses only that task's fire: a second task whose own
/// prompt file is clean runs at the same tick, even though the literal's file sits in the profile's prompts
/// directory the server-start report scans.
#[tokio::test]
async fn a_backend_literal_in_one_tasks_prompt_file_refuses_only_that_fire() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let prompts = home.path().join("prompts");
  std::fs::create_dir_all(&prompts).unwrap();
  let literal = prompts.join("literal-task.md");
  std::fs::write(&literal, "Review the diff on claude-opus-5-5.\n").unwrap();
  let clean = home.path().join("clean-task.md");
  std::fs::write(&clean, "Review the diff.\n").unwrap();
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  for (name, prompt) in [("literal-task", &literal), ("clean-task", &clean)] {
    write_task(
      home.path(),
      name,
      &json!({
        "cron": "0 8 * * *", "mode": "master",
        "prompt_file": prompt.display().to_string(), "enabled": false,
      }),
    );
  }
  scheduler.tick_at(due_clock()).await.unwrap();

  // Both tasks bound while disabled; enable each and seed its last run so the next tick fires each once.
  let mut bound = Vec::new();
  for name in ["literal-task", "clean-task"] {
    let path = home.path().join("config.d/cron.d").join(format!("{name}.yaml"));
    let mut binding: Value =
      serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let session_id = binding["session_id"].as_str().unwrap().to_string();
    seed_task_slot(
      &features,
      &session_id,
      name,
      json!({LAST_SCHEDULED_RUN: "2026-01-01T03:00:00+00:00"}),
    )
    .await;
    binding["enabled"] = json!(true);
    std::fs::write(&path, crate::yaml::dump(&binding).unwrap()).unwrap();
    bound.push((name, session_id));
  }

  scheduler.tick_at(due_clock()).await.unwrap();

  let (literal_name, literal_session) = bound[0].clone();
  let literal_meta = features.store.get_session(&literal_session).await.unwrap().unwrap();
  assert_eq!(task_slot(&literal_meta, literal_name, LAST_RUN_STATUS), Some(json!("failed")));
  let errors = posted_errors(&features, &literal_session);
  let expected = format!("{}:1 model-id claude-opus-5-5", reported_path(&literal));
  assert!(errors.iter().any(|error| error.contains(&expected)), "{errors:?}");

  let (clean_name, clean_session) = bound[1].clone();
  let clean_meta = features.store.get_session(&clean_session).await.unwrap().unwrap();
  assert_eq!(task_slot(&clean_meta, clean_name, LAST_RUN_STATUS), Some(json!("delivered")));
  let events = features.store.load_chat_events_sync(&clean_session).unwrap();
  assert!(
    events.iter().any(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
  );
}

/// The server start reports a backend literal in the profile's machinery to the bound session of each enabled task
/// as a choice to correct, and posts nothing when the machinery is clean.
#[tokio::test]
async fn the_server_start_reports_a_machinery_literal_to_each_enabled_bound_session() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  write_task(
    home.path(),
    "startup-task",
    &json!({"cron": "0 9 * * *", "handler": "synthetic_handler"}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick_at(due_clock()).await.unwrap();
  let session_id = {
    let binding: Value = serde_yaml::from_str(
      &std::fs::read_to_string(home.path().join("config.d/cron.d/startup-task.yaml")).unwrap(),
    )
    .unwrap();
    binding["session_id"].as_str().unwrap().to_string()
  };

  scheduler.report_machinery_literals().await;
  assert!(posted_errors(&features, &session_id).is_empty(), "a clean machinery posts nothing");

  std::fs::create_dir_all(home.path().join("skills")).unwrap();
  std::fs::write(home.path().join("skills/guide.md"), "Use claude-opus-5-5 for the review.\n")
    .unwrap();
  scheduler.report_machinery_literals().await;
  let errors = posted_errors(&features, &session_id);
  let expected =
    format!("{}:1 model-id claude-opus-5-5", reported_path(&home.path().join("skills/guide.md")));
  let report = errors
    .iter()
    .find(|error| error.contains(&expected))
    .unwrap_or_else(|| panic!("the report names the site: {errors:?}"));
  assert!(report.contains("scheduled runs continue"), "{report}");
}

/// The task names of a session's handler results, in the order the scheduler wrote them.
fn handler_result_tasks(features: &FeatureContext, session_id: &str) -> Vec<String> {
  features
    .store
    .load_chat_events_sync(session_id)
    .unwrap()
    .iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str)
        == Some(charliebot_core::event_types::HANDLER_RESULT)
    })
    .filter_map(|event| event.get("task").and_then(CompactValue::as_str).map(str::to_string))
    .collect()
}

/// Tick `ticks` times, one minute apart from `first`, and return each handler fire as its task and tick time.
async fn tick_each_minute(
  scheduler: &CronScheduler,
  features: &FeatureContext,
  session_id: &str,
  first: DateTime<Utc>,
  ticks: i64,
) -> Vec<(String, DateTime<Utc>)> {
  let mut fires = Vec::new();
  let mut seen = 0;
  for minute in 0..ticks {
    let now = first + chrono::Duration::minutes(minute);
    scheduler.tick_at(now).await.unwrap();
    scheduler.wait_for_handlers().await;
    let tasks = handler_result_tasks(features, session_id);
    fires.extend(tasks[seen..].iter().map(|task| (task.clone(), now)));
    seen = tasks.len();
  }
  fires
}

/// Two enabled tasks bound to one session each keep their own schedule slot: each fires at its own due minutes, and
/// the ticks never read one task's cron as a change to the other's.
#[tokio::test]
async fn two_tasks_bound_to_one_session_each_fire_at_their_own_due_minutes() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, "synthetic-shared-node").await.unwrap();
  for (name, cron) in [("synthetic-morning", "0 8 * * *"), ("synthetic-afternoon", "20 8 * * *")] {
    write_task(
      home.path(),
      name,
      &json!({"cron": cron, "handler": "synthetic_handler", "session_id": node.id, "timezone": "UTC", "enabled": true}),
    );
  }
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let day = |hour, minute, second| Utc.with_ymd_and_hms(2026, 1, 5, hour, minute, second).unwrap();

  // 07:59:30 to 08:23:30, one tick a minute: each task's due minute is the tick at :30 of that minute.
  let fires = tick_each_minute(&scheduler, &features, &node.id, day(7, 59, 30), 25).await;

  assert_eq!(
    fires,
    vec![
      ("synthetic-morning".to_string(), day(8, 0, 30)),
      ("synthetic-afternoon".to_string(), day(8, 20, 30))
    ]
  );
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, "synthetic-morning", LAST_SCHEDULED_CRON), Some(json!("0 8 * * *")));
  assert_eq!(
    task_slot(&meta, "synthetic-afternoon", LAST_SCHEDULED_CRON),
    Some(json!("20 8 * * *"))
  );
}

/// A session that holds only session-level slot keys gives its task no entry of its own. The task's first tick
/// neither replays the runs those keys show as missed nor skips its next due minute.
#[tokio::test]
async fn a_task_with_only_the_old_session_slot_neither_replays_nor_skips_its_next_due_run() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-old-slot-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("synthetic-old-slot".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  write_legacy_session_slots(
    &features,
    &node.id,
    &[
      (LAST_SCHEDULED_RUN, json!("2026-01-01T08:00:00+00:00")),
      (LAST_SCHEDULED_CRON, json!("0 8 * * *")),
      (LAST_RUN_STATUS, json!("success")),
    ],
  );
  write_task(
    home.path(),
    "synthetic-old-slot",
    &json!({"cron": "0 8 * * *", "handler": "synthetic_handler", "session_id": node.id, "timezone": "UTC", "enabled": true}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let day = |hour, minute, second| Utc.with_ymd_and_hms(2026, 1, 5, hour, minute, second).unwrap();

  let fires = tick_each_minute(&scheduler, &features, &node.id, day(7, 59, 30), 60).await;

  assert_eq!(fires, vec![("synthetic-old-slot".to_string(), day(8, 0, 30))]);
}

#[tokio::test]
async fn tick_archives_the_old_active_cron_session_when_it_binds_a_new_node() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let mut legacy_extra = Map::new();
  legacy_extra.insert(SCHEDULED_TASK.to_string(), json!("legacy-task"));
  let legacy = features
    .store
    .create_task(
      CreateTask {
        request_id: "legacy-cron-session".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("legacy-task".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      legacy_extra,
    )
    .await
    .unwrap();
  assert_eq!(legacy.status, SessionStatus::Active);
  write_legacy_session_slots(
    &features,
    &legacy.id,
    &[(LAST_SCHEDULED_RUN, json!("2026-10-01T08:00:00-07:00"))],
  );
  assert_eq!(legacy.extra.get(SCHEDULED_TASK).and_then(Value::as_str), Some("legacy-task"));
  assert!(
    features
      .store
      .list_sessions(Some(SessionStatus::Active), None, Some(true))
      .unwrap()
      .rows
      .iter()
      .any(|session| session.id == legacy.id)
  );
  let path = write_task(
    home.path(),
    "legacy-task",
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":false}),
  );

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick().await.unwrap();

  let task: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
  let bound_id = task["session_id"].as_str().unwrap();
  assert_ne!(bound_id, legacy.id);
  let archived_legacy = features.store.get_session(&legacy.id).await.unwrap().unwrap();
  assert_eq!(archived_legacy.status, SessionStatus::Archived);
  let bound = features.store.get_session(bound_id).await.unwrap().unwrap();
  assert_eq!(bound.extra.get(SCHEDULED_TASK), Some(&Value::Null));
  assert_eq!(
    task_slot(&bound, "legacy-task", LAST_SCHEDULED_RUN),
    None,
    "the bound node adopts no old slot"
  );
}

#[tokio::test]
async fn scheduled_step_run_pins_its_configured_prompt() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let parent = manager(&features, "synthetic-step-task-spec-parent").await.unwrap();
  let task = ScheduledTaskConfig {
    name: "synthetic-step-task".to_string(),
    cron: "0 3 * * *".to_string(),
    prompt_file: None,
    repo: None,
    timezone: "America/Los_Angeles".to_string(),
    enabled: true,
    allow_failure: false,
    session_id: Some(parent.id.clone()),
    mode: Some(TaskMode::Worker),
    prompt: None,
    handler: None,
    handler_args: None,
    steps: Some(vec![
      StepConfig {
        name: "select".to_string(),
        prompt_file: None,
        prompt: Some(task_spec_markdown("Select candidates.")),
        backend: None,
        distinct_backend_from: None,
      },
      StepConfig {
        name: "review".to_string(),
        prompt_file: None,
        prompt: Some(task_spec_markdown("Review the diff.")),
        backend: None,
        distinct_backend_from: None,
      },
    ]),
    improve_host: None,
    requires: None,
  };
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let (leaf, run, prompt) = scheduler
    .register_steps_work(&task, &parent, "2026-10-21T03:00:00-07:00", None, "synthetic", None)
    .await
    .unwrap();

  assert_eq!(run.kind, RunKind::ScheduledStep);
  let expected_prompt = task_spec_markdown("Select candidates.");
  assert_eq!(prompt, expected_prompt);
  assert!(leaf.task.as_ref().unwrap().goal.ends_with("\n\n## Expected Outputs\n- (none)"));
  assert_eq!(
    std::fs::read_to_string(run.task_spec_ref.as_deref().unwrap()).unwrap(),
    expected_prompt
  );
  let expected_hash = charliebot_core::text_repr::sha256_hex(&expected_prompt);
  assert_eq!(run.task_spec_hash.as_deref(), Some(expected_hash.as_str()));
  assert_eq!(
    features.store.read_run_sync(&leaf.id, &run.id).unwrap().unwrap().task_spec_ref,
    run.task_spec_ref
  );
}

/// A fire without `mode`, `handler` or `steps` is a work run on a type-less worker leaf, and no reviewer run follows
/// it. The leaf's harness then must not promise one: it carries the type-less contract instead of the implement
/// STOP line (`spawner_prompt::reviewer_run_follows` is the one decision both sides read).
#[tokio::test]
async fn auto_bind_replays_each_durable_migration_boundary_to_one_node_and_binding() {
  for fail_after in ["create", "write"] {
    let (home, tasks) = feature_context();
    let features = Arc::clone(&tasks.features);
    let task_name = format!("synthetic-replay-{fail_after}");
    let mut extra = Map::new();
    extra.insert(SCHEDULED_TASK.to_string(), json!(task_name));
    let legacy = features
      .store
      .create_task(
        CreateTask {
          request_id: format!("synthetic-replay-legacy-{fail_after}"),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some(task_name.clone()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        extra,
      )
      .await
      .unwrap();
    write_legacy_session_slots(
      &features,
      &legacy.id,
      &[(LAST_SCHEDULED_RUN, json!("2026-10-19T09:00:00+00:00"))],
    );
    let path = write_task(
      home.path(),
      &task_name,
      &json!({"cron":"0 8 * * *","handler":"user_written_handler","enabled":false}),
    );
    let node = features
      .store
      .create_task(
        CreateTask {
          request_id: format!("scheduled-node:{task_name}"),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some(task_name.clone()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .unwrap();
    if fail_after == "write" {
      let mut body =
        serde_yaml::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
      body.as_object_mut().unwrap().insert("session_id".to_string(), json!(node.id));
      std::fs::write(&path, crate::yaml::dump(&body).unwrap()).unwrap();
    }

    CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick().await.unwrap();

    let replayed: serde_yaml::Value =
      serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(replayed["session_id"].as_str(), Some(node.id.as_str()), "after {fail_after}");
    let stored_node = features.store.get_session(&node.id).await.unwrap().unwrap();
    assert_eq!(task_slot(&stored_node, &task_name, LAST_SCHEDULED_RUN), None, "after {fail_after}");
    assert_eq!(
      features.store.get_session(&legacy.id).await.unwrap().unwrap().status,
      SessionStatus::Archived
    );
    let active = features.store.list_sessions(Some(SessionStatus::Active), None, None).unwrap();
    assert_eq!(
      active.rows.iter().filter(|session| session.name == task_name).count(),
      1,
      "after {fail_after}"
    );
  }
}

#[tokio::test]
async fn scheduler_sweep_archives_a_busy_legacy_cron_session() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_name = "synthetic-sweep-task";
  let node = crate::test_support::manager(&features, "synthetic-sweep-node").await.unwrap();
  let mut extra = Map::new();
  extra.insert(SCHEDULED_TASK.to_string(), json!(task_name));
  let legacy = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-stuck-cron-session".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some(task_name.to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      extra,
    )
    .await
    .unwrap();
  features.store.mark_busy(&legacy.id, UtcDateTime::now()).unwrap();
  write_task(
    home.path(),
    task_name,
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","session_id":node.id,"enabled":false}),
  );

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick().await.unwrap();

  assert_eq!(
    features.store.get_session(&legacy.id).await.unwrap().unwrap().status,
    SessionStatus::Archived
  );
  assert!(features.store.busy_since(&legacy.id).is_some());
  assert_eq!(
    features.store.get_session(&node.id).await.unwrap().unwrap().status,
    SessionStatus::Active
  );
}

#[tokio::test]
async fn an_upcoming_occurrence_preserves_last_run_and_does_not_catch_up() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let node = crate::test_support::manager(&features, "synthetic-no-catchup-node").await.unwrap();
  let last_run = UtcDateTime::now().to_isoformat_text();
  seed_task_slot(
    &features,
    &node.id,
    "synthetic-no-catchup",
    json!({LAST_SCHEDULED_RUN: last_run, LAST_SCHEDULED_CRON: "0 0 1 1 *"}),
  )
  .await;
  write_task(
    home.path(),
    "synthetic-no-catchup",
    &json!({"cron":"0 0 1 1 *","handler":"synthetic_handler","session_id":node.id,"enabled":true}),
  );

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick().await.unwrap();

  let fresh = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(task_slot(&fresh, "synthetic-no-catchup", LAST_SCHEDULED_RUN), Some(json!(last_run)));
  assert_eq!(task_slot(&fresh, "synthetic-no-catchup", LAST_RUN_STATUS), None);
  assert!(
    !features
      .store
      .load_chat_events_sync(&node.id)
      .unwrap()
      .iter()
      .any(|event| event["type"].as_str() == Some(charliebot_core::event_types::HANDLER_RESULT))
  );
}

#[tokio::test]
async fn auto_bind_restores_a_status_archived_node_without_a_task_reopened_fact() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task_name = "synthetic-legacy-restore";
  let path = write_task(
    home.path(),
    task_name,
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":false}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick().await.unwrap();
  let first: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
  let node_id = first["session_id"].as_str().unwrap().to_string();
  let mut unbound =
    serde_yaml::from_str::<Value>(&std::fs::read_to_string(&path).unwrap()).unwrap();
  unbound.as_object_mut().unwrap().remove("session_id");
  std::fs::write(&path, crate::yaml::dump(&unbound).unwrap()).unwrap();
  features.store.archive_session(&node_id).await.unwrap();
  assert_eq!(features.store.task_state(&node_id).unwrap(), "open");

  scheduler.tick().await.unwrap();

  let restored = features.store.get_session(&node_id).await.unwrap().unwrap();
  assert_eq!(restored.status, SessionStatus::Active);
  assert_eq!(features.store.task_state(&node_id).unwrap(), "open");
  assert!(
    !features
      .store
      .load_all_facts(&node_id)
      .unwrap()
      .iter()
      .any(|event| event["type"].as_str() == Some(charliebot_core::event_types::TASK_REOPENED))
  );
  let rebound: serde_yaml::Value =
    serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
  assert_eq!(rebound["session_id"].as_str(), Some(node_id.as_str()));
}

fn worker_task(name: &str, node_id: &str, repo: Option<&Path>) -> ScheduledTaskConfig {
  ScheduledTaskConfig {
    name: name.to_string(),
    cron: "0 3 * * *".to_string(),
    prompt_file: None,
    repo: repo.map(|path| path.display().to_string()),
    timezone: "America/Los_Angeles".to_string(),
    enabled: true,
    allow_failure: false,
    session_id: Some(node_id.to_string()),
    mode: Some(TaskMode::Worker),
    prompt: Some(task_spec_markdown("Synthetic scheduled work")),
    handler: None,
    handler_args: None,
    steps: None,
    improve_host: None,
    requires: None,
  }
}

/// One task fired through the scheduler's launch path, returned with its worker leaf and the run once `done` holds.
/// A steps task fires through `execute_task`, scheduled or run now as `scheduled` says. A prompt task's round starts
/// through the bound delegation, which has no scheduled form, so `scheduled` does not apply to it.
async fn fire_until(
  tasks: &Arc<TaskRuntime>,
  task: ScheduledTaskConfig,
  scheduled: bool,
  done: fn(&FeatureContext, &str, &RunRecord) -> bool,
) -> (String, RunRecord) {
  let features = Arc::clone(&tasks.features);
  let leaf_id = if task.steps.is_some() {
    let node_id = task.session_id.clone().expect("the synthetic task is bound to a node");
    let scheduler = CronScheduler::new(Arc::clone(tasks), FireRuns::default());
    let cfg = (*features.config.get().unwrap()).clone();
    scheduler
      .execute_task(
        task,
        Some("2026-10-21T03:00:00-07:00".to_string()),
        scheduled,
        cfg,
        TickTiming::at(Utc::now()),
      )
      .await
      .unwrap();
    features
      .store
      .child_ids(&node_id)
      .unwrap()
      .first()
      .cloned()
      .expect("the fire created a worker leaf")
  } else {
    bound_round_leaf(tasks, &task, "").await.0.id
  };
  let guard = ProcessGroupGuard::new();
  let mut tracked = false;
  let run = tokio::time::timeout(std::time::Duration::from_secs(15), async {
    loop {
      if let Some(run) = features.store.list_run_records_sync(&leaf_id).unwrap().first() {
        if !tracked && let Some(pid) = run.pid {
          guard.track(pid);
          tracked = true;
        }
        if done(&features, &leaf_id, run) {
          break run.clone();
        }
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the fired run reaches the awaited state");
  (leaf_id, run)
}

/// One task fired, returned with its worker leaf and the run once the run reaches a terminal fact.
async fn fire_and_settle(
  tasks: &Arc<TaskRuntime>,
  task: ScheduledTaskConfig,
  scheduled: bool,
) -> (String, RunRecord) {
  let _features = Arc::clone(&tasks.features);
  fire_until(tasks, task, scheduled, |features, leaf_id, run| {
    let facts = features.store.load_all_facts(leaf_id).unwrap();
    charliebot_store::run_records::terminal_outcome(&facts, &run.id).unwrap().is_some()
  })
  .await
}

/// One task fired, returned with its worker leaf and the run once the launch text is written.
/// The run keeps going after this returns, so a caller asserts only what the launch records.
async fn fire_and_launch(
  tasks: &Arc<TaskRuntime>,
  task: ScheduledTaskConfig,
  scheduled: bool,
) -> (String, RunRecord) {
  let _features = Arc::clone(&tasks.features);
  fire_until(tasks, task, scheduled, |features, leaf_id, run| {
    features
      .store
      .run_dir(leaf_id, &run.id)
      .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME)
      .is_file()
  })
  .await
}

fn launch_text(features: &FeatureContext, session_id: &str, run: &RunRecord) -> String {
  std::fs::read_to_string(
    features
      .store
      .run_dir(session_id, &run.id)
      .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME),
  )
  .unwrap()
}

async fn assert_repo_fire_prepares_a_worktree() {
  let _git_lock = GIT_PROGRAM_LOCK.lock().await;
  let git = FakeGit::install();
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let checkout_home = tempfile::tempdir().unwrap();
  let repo = checkout_home.path().join("repo");
  // The worktree lock finds the repository from the files git keeps, which the fake git does not write.
  std::fs::create_dir_all(repo.join(".git")).unwrap();
  let node = manager(&features, "synthetic-worktree-node").await.unwrap();
  let task = worker_task("synthetic-worktree-task", &node.id, Some(&repo));

  let (leaf_id, run) = fire_and_settle(&tasks, task, false).await;

  assert_eq!(run.kind, RunKind::Work);
  let worktree_path =
    run.worktree_path.clone().expect("a repo-backed work run records its worktree");
  let configured_worktree_dir = features.config.get().unwrap().paths.worktree_dir.clone();
  let worktree_dir = std::fs::canonicalize(&configured_worktree_dir).unwrap();
  assert!(Path::new(&worktree_path).starts_with(&worktree_dir), "{worktree_path}");
  let branch_name = run.branch_name.as_deref().expect("a repo-backed work run records its branch");
  assert!(branch_name.starts_with("charliebot/task-"), "{branch_name}");
  let launch = launch_text(&features, &leaf_id, &run);
  assert!(launch.contains(&worktree_path), "{launch}");
  assert!(launch.contains("Synthetic scheduled work"), "{launch}");
  let requested_worktree =
    Path::new(&configured_worktree_dir).join(git_worktree_dir_name(branch_name));
  let launch_calls = [
    "-c protocol.version=0 ls-remote --symref origin".to_string(),
    "rev-parse --verify --quiet refs/remotes/origin/main".to_string(),
    worktree_add_new_branch_args(
      branch_name,
      &requested_worktree.display().to_string(),
      "origin/main",
    )
    .join(" ")
    .replacen("add ", "add --no-checkout ", 1),
  ];
  // Delivery archives the worktree's files, then removes it after the terminal fact, so the snapshot may stop at any
  // call of that cleanup. The archive's reads are left out of the comparison; every other call is a write.
  let cleanup_writes =
    [format!("worktree remove --force {worktree_path}"), "worktree prune".to_string()];
  let calls = git.calls();
  assert!(calls.starts_with(&launch_calls), "{calls:?}");
  let writes: Vec<String> = calls[launch_calls.len()..]
    .iter()
    // The checkout and the hook follow the add, at the worktree's own path.
    .filter(|call| !call.starts_with("-C ") && !call.starts_with("rev-parse --verify --quiet HEAD"))
    .filter(|call| !call.starts_with("ls-files ") && !call.starts_with("diff "))
    .cloned()
    .collect();
  assert!(cleanup_writes.starts_with(&writes), "{calls:?}");
}

/// Test ①: a fire on a pool runs on the member the pool selects for the child, not the member the bound session
/// recorded. The child keeps the pool id as its backend and records the selected member.
#[tokio::test]
#[ignore = "integration"]
async fn a_pool_fire_runs_on_the_member_the_pool_selects() {
  let (_home, tasks) = feature_context_with_auto(&["member-a", "member-b"]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = auto_manager(&features, "synthetic-auto-fire-node", "member-b").await.unwrap();
  let task = ScheduledTaskConfig {
    name: "synthetic-auto-fire".to_string(),
    cron: "0 3 * * *".to_string(),
    prompt_file: None,
    repo: None,
    timezone: "America/Los_Angeles".to_string(),
    enabled: true,
    allow_failure: false,
    session_id: Some(node.id.clone()),
    mode: Some(TaskMode::Worker),
    prompt: Some(task_spec_markdown("Summarize the queue.")),
    handler: None,
    handler_args: None,
    steps: None,
    improve_host: None,
    requires: None,
  };

  let (leaf_id, run) = fire_and_launch(&tasks, task, false).await;

  assert_eq!(
    run.backend.as_deref(),
    Some("member-a"),
    "the pool picks its first selectable member"
  );
  let leaf = features.store.get_session(&leaf_id).await.unwrap().unwrap();
  assert_eq!(leaf.backend, AUTO_POOL_ID, "the child keeps the pool id");
  assert_eq!(
    leaf.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
    Some(&json!("member-a"))
  );
}

/// Test ②: a cron child on an Auto member that runs out of quota retries on the next member as one retry run. The
/// child keeps the pool id and moves its own member, so the switch record sits in its own chat. The retry's input
/// names the failed run's directory as an absolute path, and carries the summary from the run's events log.
#[tokio::test]
#[ignore = "integration"]
async fn a_cron_child_quota_end_retries_on_the_next_auto_member() {
  let (_home, tasks) = feature_context_with_auto(&["member-a", "member-b"]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  // The bound session holds member-b. The pool's subscription position starts at the list head, so the child takes
  // member-a.
  let node = auto_manager(&features, "synthetic-auto-child-quota-node", "member-b").await.unwrap();
  let task = ScheduledTaskConfig {
    name: "synthetic-auto-child-quota".to_string(),
    cron: "0 3 * * *".to_string(),
    prompt_file: None,
    repo: None,
    timezone: "America/Los_Angeles".to_string(),
    enabled: true,
    allow_failure: false,
    session_id: Some(node.id.clone()),
    mode: Some(TaskMode::Worker),
    prompt: Some(task_spec_markdown("Summarize the queue.")),
    handler: None,
    handler_args: None,
    steps: None,
    improve_host: None,
    requires: None,
  };
  let (leaf, run) = bound_round_leaf(&tasks, &task, "").await;
  assert_eq!(
    run.backend.as_deref(),
    Some("member-a"),
    "the round runs on the member the pool selects"
  );
  // The child's run read a file before its quota error, so its events log holds the four summary parts.
  let events = [
    json!({"type":"assistant","message":{"content":[
      {"type":"text","text":"I read the entry point."},
      {"type":"tool_use","id":"tool-1","name":"Read","input":{"file_path":"/synthetic/src/main.rs"}}
    ]}}),
    json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"fn main() {}"}]}}),
    json!({"type":"assistant","message":{"content":[
      {"type":"tool_use","id":"tool-2","name":"Bash","input":{"command":"cargo test -p cron"}}
    ]}}),
  ];
  let failed_dir = features.store.run_dir(&leaf.id, &run.id);
  std::fs::create_dir_all(&failed_dir).unwrap();
  let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
  std::fs::write(
    failed_dir.join(charliebot_store::run_records::RUN_EVENTS_NAME),
    format!("{lines}\n"),
  )
  .unwrap();
  let failed = RunOutcome { exit_code: Some(1), ..RunOutcome::new(RunOutcomeKind::Failed) };
  tasks.dispatch.finish_run(&leaf.id, &run.id, failed).await.unwrap();
  let adapter = Arc::clone(&tasks.adapter);
  adapter.record_quota_failure_for_test(&leaf.id, &run.id, None);
  adapter.after_worker_run_for_test(&leaf.id, &run.id, "failed").await.unwrap();

  let runs = features.store.list_run_records_sync(&leaf.id).unwrap();
  let retries = runs
    .iter()
    .filter(|candidate| candidate.retry_of_run_id.as_deref() == Some(run.id.as_str()))
    .collect::<Vec<_>>();
  assert_eq!(retries.len(), 1, "one retry run: {runs:?}");
  let retry = retries[0];
  assert_eq!(retry.backend.as_deref(), Some("member-b"), "the next Auto member runs the retry");
  let retry_id = retry.id.clone();

  let switches = features
    .store
    .load_chat_events_sync(&leaf.id)
    .unwrap()
    .iter()
    .map(|event| event.to_value())
    .filter(|event| event["type"] == event_types::QUOTA_FAILOVER)
    .collect::<Vec<_>>();
  assert_eq!(switches.len(), 1, "one switch record in the child's chat: {switches:?}");
  assert_eq!(switches[0]["from"], "member-a");
  assert_eq!(switches[0]["to"], "member-b");
  assert_eq!(switches[0]["set"], AUTO_POOL_ID);
  assert_eq!(switches[0]["summary"], charliebot_tasks::handoff::SUMMARY_OK);
  let leaf_meta = features.store.get_session(&leaf.id).await.unwrap().unwrap();
  assert_eq!(leaf_meta.backend, AUTO_POOL_ID, "the child keeps the pool id");
  assert_eq!(
    leaf_meta.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
    Some(&json!("member-b"))
  );
  let node_meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(
    node_meta.extra(charliebot_agents::model_pool::POOL_MEMBER_FIELD),
    Some(&json!("member-b")),
    "the child's switch leaves the bound session's member alone"
  );

  let deadline = Instant::now() + std::time::Duration::from_secs(15);
  loop {
    let facts = features.store.load_all_facts(&leaf.id).unwrap();
    if charliebot_store::run_records::terminal_outcome(&facts, &retry_id).unwrap().is_some() {
      break;
    }
    assert!(Instant::now() < deadline, "the retry run settles");
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
  }
  let prompt = std::fs::read_to_string(
    features
      .store
      .run_dir(&leaf.id, &retry_id)
      .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME),
  )
  .unwrap();
  assert!(prompt.contains(&failed_dir.display().to_string()), "{prompt}");
  assert!(prompt.contains("Handoff summary:"), "{prompt}");
  assert!(prompt.contains("in progress: $ Bash cargo test -p cron (no result yet)"), "{prompt}");
  assert!(prompt.contains("files: /synthetic/src/main.rs"), "{prompt}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_bound_round_without_steps_prepares_a_worktree_for_its_run() {
  assert_repo_fire_prepares_a_worktree().await;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_steps_task_launches_its_first_step_prompt_in_either_launch_path() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  for scheduled in [true, false] {
    let log = LogCapture::default();
    let _log_guard = log.install();
    let node =
      manager(&features, &format!("synthetic-step-launch-node-{scheduled}")).await.unwrap();
    let mut task = worker_task("synthetic-step-launch-task", &node.id, None);
    task.prompt = None;
    task.steps = Some(vec![
      StepConfig {
        name: "select".to_string(),
        prompt_file: None,
        prompt: Some(task_spec_markdown("Select candidates.")),
        backend: None,
        distinct_backend_from: None,
      },
      StepConfig {
        name: "review".to_string(),
        prompt_file: None,
        prompt: Some(task_spec_markdown("Review the diff.")),
        backend: None,
        distinct_backend_from: None,
      },
    ]);

    seed_task_slot(&features, &node.id, &task.name, json!({LAST_RUN_STATUS: "failed"})).await;

    let (leaf_id, run) = fire_and_launch(&tasks, task, scheduled).await;

    let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
    assert_eq!(
      task_slot(&meta, "synthetic-step-launch-task", LAST_RUN_STATUS),
      Some(json!("delivered")),
      "scheduled = {scheduled}"
    );
    assert_eq!(run.kind, RunKind::ScheduledStep, "scheduled = {scheduled}");
    assert_eq!(run.sequence_ref.as_ref().map(|sequence| sequence.position), Some(0));
    assert_eq!(run.worktree_path, None);
    let launch = launch_text(&features, &leaf_id, &run);
    assert!(launch.contains("Select candidates."), "{launch}");
    assert!(!launch.contains("Review the diff."), "{launch}");
    // Only a scheduled fire writes its started outcome to the server log.
    let delivered =
      log.text().lines().filter(|line| line.contains("scheduled_fire_delivered")).count();
    assert_eq!(delivered, usize::from(scheduled), "scheduled = {scheduled}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_task_without_a_repo_runs_without_a_worktree() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-repo-less-node").await.unwrap();
  let task = worker_task("synthetic-repo-less-task", &node.id, None);

  let (leaf_id, run) = fire_and_settle(&tasks, task, false).await;

  assert_eq!(run.kind, RunKind::Work);
  assert_eq!(run.worktree_path, None);
  assert_eq!(run.branch_name, None);
  let worktree_dir = features.config.get().unwrap().paths.worktree_dir.clone();
  let launch = launch_text(&features, &leaf_id, &run);
  assert!(launch.contains("Synthetic scheduled work"), "{launch}");
  assert!(!launch.contains(&worktree_dir), "{launch}");
}

const LAUNCH_HOST: &str = "synthetic-launch-host";

/// The verdict of `LAUNCH_HOST` that lets a round start: the host answers ok.
fn launch_host_verdict() -> HostLogin {
  HostLogin {
    alias: LAUNCH_HOST.to_string(),
    status: "ok".to_string(),
    detail: "Synthetic login check".to_string(),
    last_change_at: "2026-06-01T00:00:00+00:00".to_string(),
    awaits_approval: false,
  }
}

/// A repo round of a task that names an `improve_host` runs where the launcher decides. The server prepares no
/// worktree for it and its brief names none: a worktree path here would be a place that is absent where the run
/// executes, and the round's protocol on the launcher's host owns the working place.
#[tokio::test]
#[ignore = "integration"]
async fn a_repo_round_with_an_improve_host_prepares_no_worktree_and_names_none() {
  let _git_lock = GIT_PROGRAM_LOCK.lock().await;
  let git = FakeGit::install();
  let (_home, tasks) = feature_context_with_login_hosts(&[LAUNCH_HOST]);
  let features = Arc::clone(&tasks.features);
  let home = features.config.get().unwrap().charliebot_home.clone();
  set_host_login(&home, launch_host_verdict());
  install_execution(&tasks).await;
  let checkout_home = tempfile::tempdir().unwrap();
  let repo = checkout_home.path().join("repo");
  std::fs::create_dir(&repo).unwrap();
  let node = keyed_manager(&features, "synthetic-launcher-node").await.unwrap();
  let task = ScheduledTaskConfig {
    improve_host: Some(LAUNCH_HOST.to_string()),
    requires: None,
    ..worker_task("synthetic-launcher-task", &node.id, Some(&repo))
  };

  let (leaf_id, run) = fire_and_settle(&tasks, task, true).await;

  let leaf = features.store.get_session(&leaf_id).await.unwrap().unwrap();
  assert_eq!(leaf.task.as_ref().and_then(|spec| spec.improve_host.as_deref()), Some(LAUNCH_HOST));
  assert_eq!(run.kind, RunKind::Work);
  assert_eq!(run.worktree_path, None, "an improve-host round prepares no worktree");
  assert_eq!(run.branch_name, None, "an improve-host round starts no branch");
  let worktree_dir = features.config.get().unwrap().paths.worktree_dir.clone();
  let launch = launch_text(&features, &leaf_id, &run);
  assert!(launch.contains("Synthetic scheduled work"), "{launch}");
  assert!(!launch.contains(&worktree_dir), "{launch}");
  assert!(!launch.contains("charliebot/task-"), "{launch}");
  assert!(git.calls().is_empty(), "the launch prepares no worktree: {:?}", git.calls());
}

/// A handler task bound to a fresh manager node, its yaml rewritten with the binding.
async fn bound_handler_task(tasks: &Arc<TaskRuntime>, name: &str) -> (PathBuf, SessionMetadata) {
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, &format!("{name}-node")).await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  let path = write_task(
    &home,
    name,
    &json!({"cron": "* * * * *", "handler": "synthetic_handler", "enabled": true, "timezone": "UTC", "session_id": node.id}),
  );
  (path, node)
}

fn utc_at(minute: u32, second: u32) -> DateTime<Utc> {
  Utc.with_ymd_and_hms(2026, 6, 1, 0, minute, second).unwrap()
}

/// A prompt task bound to a fresh manager node, ticking every minute. Its round starts through the bound delegation,
/// and that round's process stays open.
async fn held_worker_task(
  tasks: &Arc<TaskRuntime>,
  name: &str,
) -> (ScheduledTaskConfig, SessionMetadata) {
  let features = Arc::clone(&tasks.features);
  let node = manager(&features, &format!("{name}-node")).await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_prompted_task(
    &home,
    name,
    &json!({
      "cron": "* * * * *", "mode": "worker", "enabled": true,
      "timezone": "UTC", "session_id": node.id,
    }),
  );
  let task = crate::loader::read_snapshot(&features, &features.config.get().unwrap())
    .unwrap()
    .tasks
    .into_iter()
    .find(|task| task.name == name)
    .expect("the written task loads");
  (task, node)
}

/// The number of rounds a node has started, each one a worker session bound under it.
fn round_count(features: &FeatureContext, node_id: &str) -> usize {
  features.store.child_ids(node_id).unwrap().len()
}

/// The session and run of the first round under `node_id` to reach a running run, waited for up to 15 seconds.
/// The run's process joins `processes`, so the test ends even when it fails before `end_round`.
async fn wait_for_running_round(
  tasks: &Arc<TaskRuntime>,
  processes: &ProcessGroupGuard,
  node_id: &str,
) -> (String, RunRecord) {
  let features = Arc::clone(&tasks.features);
  let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), async {
    loop {
      for leaf_id in features.store.child_ids(node_id).unwrap() {
        for run in features.store.list_run_records_sync(&leaf_id).unwrap() {
          let node = features.store.node_state(&leaf_id).unwrap();
          if matches!(
            node.display_state(&run, &mut HostBoot::default()).unwrap(),
            RunDisplayState::Running
          ) {
            processes.track(run.pid.expect("a running run has a process"));
            return (leaf_id, run);
          }
        }
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  })
  .await;
  match outcome {
    Ok(round) => round,
    Err(_) => panic!("a round reaches a running run; rounds: {}", round_states(tasks, node_id)),
  }
}

/// Each run under `node_id`'s rounds with its display state and process, for a failure message.
fn round_states(tasks: &Arc<TaskRuntime>, node_id: &str) -> String {
  let features = Arc::clone(&tasks.features);
  let mut states = Vec::new();
  for leaf_id in features.store.child_ids(node_id).unwrap() {
    let node = features.store.node_state(&leaf_id).unwrap();
    for run in features.store.list_run_records_sync(&leaf_id).unwrap() {
      let state = node.display_state(&run, &mut HostBoot::default());
      states.push(format!("{leaf_id}/{} pid={:?} state={state:?}", run.id, run.pid));
    }
  }
  format!("{states:?}")
}

/// The end of a held round: its process killed, and its run waited for until a terminal fact lands.
async fn end_round(tasks: &Arc<TaskRuntime>, leaf_id: &str, run: &RunRecord) {
  let features = Arc::clone(&tasks.features);
  let pid = run.pid.expect("a running round has a process");
  nix::sys::signal::kill(Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
  tokio::time::timeout(std::time::Duration::from_secs(15), async {
    loop {
      let facts = features.store.load_all_facts(leaf_id).unwrap();
      if charliebot_store::run_records::terminal_outcome(&facts, &run.id).unwrap().is_some() {
        return;
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  })
  .await
  .expect("the ended round reaches a terminal fact");
}

fn skipped_events(features: &FeatureContext, session_id: &str) -> Vec<CompactValue> {
  features
    .store
    .load_chat_events_sync(session_id)
    .unwrap()
    .into_iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str)
        == Some(charliebot_core::event_types::SCHEDULED_RUN_SKIPPED)
    })
    .collect()
}

fn handler_results(features: &FeatureContext, session_id: &str) -> usize {
  features
    .store
    .load_chat_events_sync(session_id)
    .unwrap()
    .iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str)
        == Some(charliebot_core::event_types::HANDLER_RESULT)
    })
    .count()
}

#[tokio::test]
#[ignore = "integration"]
async fn a_due_tick_skips_while_the_previous_round_is_in_flight_and_consumes_the_delayed_occurrences()
 {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let (task, node) = held_worker_task(&tasks, "code-health").await;
  let processes = ProcessGroupGuard::new();
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  // The session starts the task's round itself; the due fires below all meet that round in flight.
  bound_round_leaf(&tasks, &task, "").await;
  let (first_round, first_run) = wait_for_running_round(&tasks, &processes, &node.id).await;

  // Several due ticks arrived while the first round was still running: one judgment at 00:04 consumes the
  // occurrences 00:01-00:04, no second round joins the running one.
  scheduler.tick_at(utc_at(4, 0)).await.unwrap();
  let skips = skipped_events(&features, &node.id);
  assert_eq!(skips.len(), 1, "{skips:?}");
  assert_eq!(skips[0].get("task").and_then(CompactValue::as_str), Some("code-health"));
  let reason = skips[0].get("reason").and_then(CompactValue::as_str).unwrap();
  assert!(reason.starts_with("previous round still running"), "{reason}");
  assert_eq!(
    round_count(&features, &node.id),
    1,
    "the running round was never joined by a second one"
  );
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(
    task_slot(&meta, "code-health", LAST_RUN_STATUS).as_ref().and_then(Value::as_str),
    Some("skipped")
  );
  assert_eq!(
    task_slot(&meta, "code-health", LAST_SCHEDULED_RUN).as_ref().and_then(Value::as_str),
    Some("2026-06-01T00:04:00+00:00")
  );

  // The running round ends; a mid-minute tick is not on the cron grid, so nothing fires there and the anchor stays
  // where the skip left it. The next fire lands on 00:05, the next occurrence from the anchor.
  end_round(&tasks, &first_round, &first_run).await;
  scheduler.tick_at(utc_at(2, 30)).await.unwrap();
  assert_eq!(round_count(&features, &node.id), 1, "no fire at the completion moment");
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(
    task_slot(&meta, "code-health", LAST_SCHEDULED_RUN).as_ref().and_then(Value::as_str),
    Some("2026-06-01T00:04:00+00:00")
  );
  // The 00:05 fire starts no worker: a prompt fire queues its trigger input in the session, which decides the round.
  scheduler.tick_at(utc_at(5, 0)).await.unwrap();
  assert_eq!(round_count(&features, &node.id), 1, "a prompt fire starts no worker");
  let triggers: Vec<CompactValue> = pending_inputs(&tasks, &node.id)
    .into_iter()
    .filter(|event| {
      event
        .get("id")
        .and_then(CompactValue::as_str)
        .is_some_and(|id| id.starts_with("cron:code-health:"))
    })
    .collect();
  assert_eq!(triggers.len(), 1, "the fire queues one trigger input");
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(
    task_slot(&meta, "code-health", LAST_SCHEDULED_RUN).as_ref().and_then(Value::as_str),
    Some("2026-06-01T00:05:00+00:00")
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_round_in_flight_in_persisted_state_skips_a_due_tick_on_a_fresh_scheduler() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let (task, node) = held_worker_task(&tasks, "code-health").await;
  let processes = ProcessGroupGuard::new();
  bound_round_leaf(&tasks, &task, "").await;
  let (round, run) = wait_for_running_round(&tasks, &processes, &node.id).await;

  // A restart gives the new scheduler no state of its own: the running round is still in flight in its runs.
  let restarted = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  restarted.tick_at(utc_at(4, 0)).await.unwrap();
  let skips = skipped_events(&features, &node.id);
  assert_eq!(skips.len(), 1, "{skips:?}");
  assert_eq!(
    round_count(&features, &node.id),
    1,
    "the restarted scheduler started no second round"
  );
  end_round(&tasks, &round, &run).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_steps_round_refuses_a_manual_fire_and_starts_no_run() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = manager(&features, "synthetic-steps-refuse-node").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  let step_prompt = home.join("code-health-step.md");
  std::fs::write(&step_prompt, task_spec_markdown("Run the scheduled step.")).unwrap();
  write_task(
    &home,
    "code-health",
    &json!({
      "cron": "* * * * *", "enabled": true, "timezone": "UTC", "session_id": node.id,
      "steps": [{"name": "work", "prompt_file": step_prompt.display().to_string()}],
    }),
  );
  let task = crate::loader::read_snapshot(&features, &features.config.get().unwrap())
    .unwrap()
    .tasks
    .into_iter()
    .find(|task| task.name == "code-health")
    .expect("the written task loads");
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let (round, _, _) = scheduler
    .register_steps_work(&task, &node, "2026-06-01T00:00:00+00:00", None, "synthetic", None)
    .await
    .unwrap();

  let Err(RunError::RoundInFlight { task: task_name, round: refused }) =
    scheduler.run_now("code-health").await
  else {
    panic!("a manual fire with a steps round in flight is refused");
  };
  assert_eq!(task_name, "code-health");
  assert_eq!(refused, round.id);
  assert_eq!(round_count(&features, &node.id), 1, "the refused fire started no round");
  assert_eq!(features.store.list_run_records_sync(&round.id).unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_manual_fire_queues_its_trigger_input_and_keeps_the_due_tick_from_starting_a_round() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let (_task, node) = held_worker_task(&tasks, "code-health").await;
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  match scheduler.run_now("code-health").await {
    Ok(_) => {}
    Err(RunError::Failed(message)) => panic!("the manual fire failed: {message}"),
    Err(_) => panic!("the manual fire was refused"),
  }
  let inputs = pending_inputs(&tasks, &node.id);
  assert_eq!(inputs.len(), 1, "a manual prompt fire queues its trigger input: {inputs:?}");
  assert!(
    inputs[0]
      .get("id")
      .and_then(CompactValue::as_str)
      .is_some_and(|id| id.starts_with("cron:code-health:")),
    "{inputs:?}"
  );

  // The next occurrence after the manual fire is due two minutes later; the queued input of the task holds it.
  scheduler.tick_at(Utc::now() + chrono::Duration::minutes(2)).await.unwrap();
  let skips = skipped_events(&features, &node.id);
  assert_eq!(skips.len(), 1, "{skips:?}");
  let reason = skips[0].get("reason").and_then(CompactValue::as_str).unwrap();
  assert!(reason.starts_with("previous round still running (input "), "{reason}");
  assert_eq!(
    round_count(&features, &node.id),
    0,
    "neither the manual fire nor the due tick started a worker"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_steps_round_stays_in_flight_until_its_chain_settles() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let cfg = (*features.config.get().unwrap()).clone();
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let firing = "2026-06-01T00:00:00+00:00";
  let steps_task = |node_id: &str| {
    let mut task = worker_task("synthetic-steps-in-flight", node_id, None);
    task.prompt = None;
    task.steps = Some(vec![
      StepConfig {
        name: "select".to_string(),
        prompt_file: None,
        prompt: Some(task_spec_markdown("Select candidates.")),
        backend: None,
        distinct_backend_from: None,
      },
      StepConfig {
        name: "review".to_string(),
        prompt_file: None,
        prompt: Some(task_spec_markdown("Review the diff.")),
        backend: None,
        distinct_backend_from: None,
      },
    ]);
    task
  };
  // Step 0 is registered and not yet launched: a queued run keeps the round in flight.
  let node = manager(&features, "synthetic-steps-passed-node").await.unwrap();
  let task = steps_task(&node.id);
  let (leaf, step0, _) =
    scheduler.register_steps_work(&task, &node, firing, None, "synthetic", None).await.unwrap();
  assert_eq!(
    crate::rounds::round_in_flight(&features, &task, &node.id, &cfg).unwrap(),
    Some(leaf.id.clone())
  );

  // Step 0 passed with exit 0 and step 1 is not registered yet: the chain awaits its next step. The round is
  // still in flight in the gap between the two steps.
  let guard = features.store.control_lock().await;
  let passed = RunOutcome { exit_code: Some(0), ..RunOutcome::new(RunOutcomeKind::Success) };
  features.store.record_finish_locked(guard, &leaf.id, &step0.id, passed).await.unwrap();
  assert_eq!(
    crate::rounds::round_in_flight(&features, &task, &node.id, &cfg).unwrap(),
    Some(leaf.id.clone())
  );

  // A failed step 0 settles the chain with a report, so its round is no longer in flight.
  let failed_node = manager(&features, "synthetic-steps-failed-node").await.unwrap();
  let failed_task = steps_task(&failed_node.id);
  let (failed_leaf, failed_step0, _) = scheduler
    .register_steps_work(&failed_task, &failed_node, firing, None, "synthetic", None)
    .await
    .unwrap();
  let guard = features.store.control_lock().await;
  let failed = RunOutcome { exit_code: Some(1), ..RunOutcome::new(RunOutcomeKind::Failed) };
  features
    .store
    .record_finish_locked(guard, &failed_leaf.id, &failed_step0.id, failed)
    .await
    .unwrap();
  assert_eq!(
    crate::rounds::round_in_flight(&features, &failed_task, &failed_node.id, &cfg).unwrap(),
    None
  );
}

/// The round leaf under `node_id`: each steps fire registers one leaf there.
fn only_round_leaf(features: &FeatureContext, node_id: &str) -> String {
  let mut leaves = features.store.child_ids(node_id).unwrap();
  assert_eq!(leaves.len(), 1, "one steps fire is one round: {leaves:?}");
  leaves.remove(0)
}

/// The step runs of a round, in position order.
fn step_runs(features: &FeatureContext, leaf_id: &str) -> Vec<RunRecord> {
  let mut runs = features.store.list_run_records_sync(leaf_id).unwrap();
  runs.sort_by_key(|run| run.sequence_ref.as_ref().map(|seq| seq.position));
  runs
}

/// The round's two step runs once both have ended, in position order.
async fn ended_steps(features: &FeatureContext, leaf_id: &str) -> Vec<RunRecord> {
  settle_until(|| {
    let runs = features.store.list_run_records_sync(leaf_id)?;
    Ok(runs.len() == 2 && runs.iter().all(|run| run.ended_at.is_some()))
  })
  .await
  .unwrap();
  step_runs(features, leaf_id)
}

/// A steps task bound to a fresh manager node, fired at minute 1 on a floor that holds its step 0. Returns the node,
/// the task, the round's leaf and step 0's run id once the launch holds step 0.
async fn held_steps_round(
  tasks: &Arc<TaskRuntime>,
  name: &str,
) -> (SessionMetadata, ScheduledTaskConfig, String, String) {
  let features = Arc::clone(&tasks.features);
  install_execution(tasks).await;
  let node = manager(&features, &format!("{name}-node")).await.unwrap();
  let task = write_steps_task(tasks, name, &node);
  CronScheduler::new(Arc::clone(tasks), FireRuns::default()).tick_at(utc_at(1, 30)).await.unwrap();
  let leaf_id = only_round_leaf(&features, &node.id);
  let step0 = step_runs(&features, &leaf_id).first().expect("step 0 is registered").id.clone();
  let key = (leaf_id.clone(), step0.clone());
  settle_until(|| Ok(tasks.adapter.held_runs().contains(&key))).await.unwrap();
  (node, task, leaf_id, step0)
}

/// The low-disk check holds a steps round's first step. The held step keeps its round busy, so a fire in the meantime is
/// skipped. When the space returns, the held step runs once and the second step follows it.
#[tokio::test]
#[ignore = "integration"]
async fn a_held_first_step_keeps_its_round_busy_and_both_steps_run_in_order_when_space_returns() {
  let (_home, tasks, floor) = feature_context_with_disk_floor(LOW_DISK_FLOOR_GIB);
  let features = Arc::clone(&tasks.features);
  let cfg = (*features.config.get().unwrap()).clone();
  let (node, task, leaf_id, step0) = held_steps_round(&tasks, "synthetic-steps-held").await;

  let held = features.store.read_run_sync(&leaf_id, &step0).unwrap().expect("step 0 is recorded");
  assert!(
    held.pid.is_none() && held.held_since.is_some(),
    "a held step has no process and a first hold time"
  );
  assert_eq!(features.store.run_display_state(&leaf_id, &step0).unwrap(), RunDisplayState::Queued);
  assert_eq!(
    crate::rounds::round_in_flight(&features, &task, &node.id, &cfg).unwrap(),
    Some(leaf_id.clone()),
    "the held step keeps the round in flight"
  );

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(utc_at(2, 30)).await.unwrap();
  let skips = skipped_events(&features, &node.id);
  let busy = skips.iter().any(|skip| {
    skip
      .get("reason")
      .and_then(CompactValue::as_str)
      .is_some_and(|reason| reason.starts_with("previous round still running"))
  });
  assert!(busy, "a fire while step 0 is held is skipped as busy: {skips:?}");
  assert_eq!(
    features.store.list_run_records_sync(&leaf_id).unwrap().len(),
    1,
    "no second step starts"
  );

  floor.set(&tasks, 0).unwrap();
  tasks.adapter.start_held_runs(UtcDateTime::now()).await.unwrap();
  let runs = ended_steps(&features, &leaf_id).await;
  assert_eq!(runs[0].id, step0, "the held step is the first step, and it runs once");
  assert_eq!(runs.iter().map(|run| run.exit_code).collect::<Vec<_>>(), [Some(0), Some(0)]);
  assert!(runs[1].started_at >= runs[0].ended_at, "the second step starts after the first ends");
}

/// A restart while the first step is held keeps it held: the boot pass holds it again, and when the space returns the
/// held-run pass starts it once. The round then runs its second step.
#[tokio::test]
#[ignore = "integration"]
async fn a_held_first_step_starts_once_across_a_restart_when_space_returns() {
  let (home, tasks, floor) = feature_context_with_disk_floor(LOW_DISK_FLOOR_GIB);
  let (_node, _task, leaf_id, step0) = held_steps_round(&tasks, "synthetic-steps-restart").await;
  drop(tasks);

  let (_home, tasks) = feature_context_on_home(home, &floor);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  recovery::reconcile_task_tree(&tasks.features, &tasks.adapter).await.unwrap();
  let key = (leaf_id.clone(), step0.clone());
  settle_until(|| Ok(tasks.adapter.held_runs().contains(&key))).await.unwrap();
  let held = features.store.read_run_sync(&leaf_id, &step0).unwrap().expect("step 0 is recorded");
  assert!(held.pid.is_none(), "still held after the restart while the disk is low");

  floor.set(&tasks, 0).unwrap();
  tasks.adapter.start_held_runs(UtcDateTime::now()).await.unwrap();
  let runs = ended_steps(&features, &leaf_id).await;
  assert_eq!(runs[0].id, step0, "the held step starts once across the restart");
  assert_eq!(runs.iter().map(|run| run.exit_code).collect::<Vec<_>>(), [Some(0), Some(0)]);
}

/// A stop of the held first step ends the round: the held-run pass releases the step without a launch, and the round
/// registers no second step and is no longer in flight.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_of_a_held_first_step_ends_the_round_without_a_second_step() {
  let (_home, tasks, _floor) = feature_context_with_disk_floor(LOW_DISK_FLOOR_GIB);
  let features = Arc::clone(&tasks.features);
  let cfg = (*features.config.get().unwrap()).clone();
  let (node, task, leaf_id, step0) = held_steps_round(&tasks, "synthetic-steps-stopped").await;

  features.store.request_stop(&leaf_id, &step0, "manager stopped the step").await.unwrap();
  tasks.adapter.start_held_runs(UtcDateTime::now()).await.unwrap();
  // The stop's launch records the withhold on the leaf, as a stopped queued step's launch does.
  settle_until(|| {
    let facts = features.store.load_all_facts(&leaf_id).unwrap();
    let withheld = facts.iter().any(|fact| {
      fact.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_LAUNCH_WITHHELD)
    });
    Ok(withheld)
  })
  .await
  .unwrap();
  assert!(
    !tasks.adapter.held_runs().contains(&(leaf_id.clone(), step0.clone())),
    "the stopped step leaves the hold"
  );

  let run = features.store.read_run_sync(&leaf_id, &step0).unwrap().expect("step 0 is recorded");
  assert!(run.pid.is_none(), "a stopped step never launches");
  assert_eq!(features.store.run_display_state(&leaf_id, &step0).unwrap(), RunDisplayState::Stopped);
  assert_eq!(
    features.store.list_run_records_sync(&leaf_id).unwrap().len(),
    1,
    "no second step is registered"
  );
  assert_eq!(crate::rounds::round_in_flight(&features, &task, &node.id, &cfg).unwrap(), None);
}

/// A stop of the held first step, then a restart before the held-run pass: the boot pass holds the stopped step again, the
/// pass withholds its launch, and the round ends without a second step.
#[tokio::test]
#[ignore = "integration"]
async fn a_stop_of_a_held_first_step_survives_a_restart_and_ends_the_round() {
  let (home, tasks, floor) = feature_context_with_disk_floor(LOW_DISK_FLOOR_GIB);
  let (node, task, leaf_id, step0) =
    held_steps_round(&tasks, "synthetic-steps-stopped-restart").await;
  tasks.features.store.request_stop(&leaf_id, &step0, "manager stopped the step").await.unwrap();
  drop(tasks);

  let (_home, tasks) = feature_context_on_home(home, &floor);
  let features = Arc::clone(&tasks.features);
  let cfg = (*features.config.get().unwrap()).clone();
  install_execution(&tasks).await;
  recovery::reconcile_task_tree(&tasks.features, &tasks.adapter).await.unwrap();
  let key = (leaf_id.clone(), step0.clone());
  settle_until(|| Ok(tasks.adapter.held_runs().contains(&key))).await.unwrap();

  tasks.adapter.start_held_runs(UtcDateTime::now()).await.unwrap();
  settle_until(|| {
    let facts = features.store.load_all_facts(&leaf_id)?;
    let withheld = facts.iter().any(|fact| {
      fact.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_LAUNCH_WITHHELD)
    });
    Ok(withheld)
  })
  .await
  .unwrap();
  assert!(!tasks.adapter.held_runs().contains(&key), "the stopped step leaves the hold");

  let run = features.store.read_run_sync(&leaf_id, &step0).unwrap().expect("step 0 is recorded");
  assert!(run.pid.is_none(), "a stopped step never launches after the restart");
  assert_eq!(
    features.store.list_run_records_sync(&leaf_id).unwrap().len(),
    1,
    "no second step is registered"
  );
  assert_eq!(crate::rounds::round_in_flight(&features, &task, &node.id, &cfg).unwrap(), None);
}

/// A two-step worker task on disk, bound to `node` and due every minute in UTC, loaded as the scheduler loads it.
fn write_steps_task(
  tasks: &Arc<TaskRuntime>,
  name: &str,
  node: &SessionMetadata,
) -> ScheduledTaskConfig {
  let features = Arc::clone(&tasks.features);
  let home = features.config.get().unwrap().charliebot_home.clone();
  let select = home.join(format!("{name}-select.md"));
  let review = home.join(format!("{name}-review.md"));
  std::fs::write(&select, task_spec_markdown("Select candidates.")).unwrap();
  std::fs::write(&review, task_spec_markdown("Review the diff.")).unwrap();
  write_task(
    &home,
    name,
    &json!({
      "cron": "* * * * *", "mode": "worker", "enabled": true, "timezone": "UTC", "session_id": node.id,
      "steps": [
        {"name": "select", "prompt_file": select.display().to_string()},
        {"name": "review", "prompt_file": review.display().to_string()},
      ],
    }),
  );
  crate::loader::read_snapshot(&features, &features.config.get().unwrap())
    .unwrap()
    .tasks
    .into_iter()
    .find(|task| task.name == name)
    .expect("the written steps task loads")
}

/// A steps fire registered step 0 and the server restarted before its launch. The rebuilt scheduler ticks in the same
/// minute: the occurrence is not skipped behind its own unlaunched round, step 0 ends failed with the restart named, and
/// the next due fire is not held by it.
#[tokio::test]
#[ignore = "integration"]
async fn a_rebuilt_scheduler_fails_the_unlaunched_step_zero_it_registered_for_the_same_minute() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let cfg = (*features.config.get().unwrap()).clone();
  let node = manager(&features, "synthetic-steps-rebuilt-node").await.unwrap();
  let task = write_steps_task(&tasks, "synthetic-steps-rebuilt", &node);
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let firing = "2026-06-01T00:01:00+00:00";
  let (leaf, step0, _) =
    scheduler.register_steps_work(&task, &node, firing, None, "synthetic", None).await.unwrap();

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(utc_at(1, 30)).await.unwrap();
  let skips = skipped_events(&features, &node.id);
  assert!(skips.is_empty(), "{skips:?}");
  assert_eq!(
    features.store.list_run_records_sync(&leaf.id).unwrap().len(),
    1,
    "no second step 0 is registered"
  );

  let run = features.store.read_run_sync(&leaf.id, &step0.id).unwrap().expect("step 0 is listed");
  assert!(
    run.pid.is_none(),
    "step 0 must not launch from the registration of a restarted fire: {run:?}"
  );
  let facts = features.store.load_all_facts(&leaf.id).unwrap();
  let outcome = charliebot_store::run_records::terminal_outcome(&facts, &step0.id).unwrap();
  assert_eq!(outcome, Some(RunOutcomeKind::Failed), "{run:?}");
  assert!(run.error.as_deref().is_some_and(|error| error.contains("restart")), "{:?}", run.error);
  assert_eq!(features.store.task_state(&leaf.id).unwrap(), "archived");
  assert_eq!(crate::rounds::round_in_flight(&features, &task, &node.id, &cfg).unwrap(), None);

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(utc_at(2, 30)).await.unwrap();
  assert!(skipped_events(&features, &node.id).is_empty());
  assert_eq!(round_count(&features, &node.id), 2, "the next due fire starts a new round");
  let next_leaf = features
    .store
    .child_ids(&node.id)
    .unwrap()
    .into_iter()
    .find(|id| id != &leaf.id)
    .expect("the next due fire created a second leaf");
  let settled = tokio::time::timeout(std::time::Duration::from_secs(15), async {
    loop {
      let runs = features.store.list_run_records_sync(&next_leaf).unwrap();
      let facts = features.store.load_all_facts(&next_leaf).unwrap();
      if !runs.is_empty()
        && runs.iter().all(|run| {
          charliebot_store::run_records::terminal_outcome(&facts, &run.id).unwrap().is_some()
        })
      {
        break;
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  })
  .await;
  assert!(settled.is_ok(), "the next due fire's step 0 finishes cleanly");
}

#[tokio::test]
async fn the_due_fire_ignores_stuck_disk_state_and_a_manual_run_starts_with_no_round_in_flight() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let (_path, node) = bound_handler_task(&tasks, "code-health").await;
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick_at(utc_at(0, 30)).await.unwrap();
  scheduler.wait_for_handlers().await;

  // Stuck on-disk signals: a thread record whose status says running with a pid that no longer exists, and
  // node bookkeeping stuck at running. No round is in flight, so the due fire proceeds.
  let thread_path = features.store.thread_metadata_path(&node.id, "stuck-thread");
  std::fs::create_dir_all(thread_path.parent().unwrap()).unwrap();
  std::fs::write(
    &thread_path,
    crate::yaml::dump(&json!({
      "id": "stuck-thread", "session_id": node.id, "description": "stuck round",
      "status": "running", "pid": 999999,
    }))
    .unwrap(),
  )
  .unwrap();
  seed_task_slot(
    &features,
    &node.id,
    "code-health",
    json!({LAST_SCHEDULED_RUN: "2026-06-01T00:00:00+00:00", LAST_RUN_STATUS: "running"}),
  )
  .await;
  scheduler.tick_at(utc_at(1, 0)).await.unwrap();
  scheduler.wait_for_handlers().await;
  assert_eq!(
    handler_results(&features, &node.id),
    2,
    "the due fire proceeds past the running disk state"
  );

  // A manual run with no round in flight starts and records its handler result.
  match scheduler.run_now("code-health").await {
    Ok(_) => {}
    Err(RunError::Failed(message)) => panic!("the manual run failed: {message}"),
    Err(_) => panic!("the manual run failed"),
  }
  assert_eq!(handler_results(&features, &node.id), 3);
}

const GATED_ALIAS: &str = "synthetic-login-host";
const GATED_DETAIL: &str = "Synthetic login check\nhttps://login.example.internal/check";

/// The verdict the stub host reports for `GATED_ALIAS`, changed at `since`.
fn gate_verdict(status: &str, since: &str) -> HostLogin {
  HostLogin {
    alias: GATED_ALIAS.to_string(),
    status: status.to_string(),
    detail: GATED_DETAIL.to_string(),
    last_change_at: since.to_string(),
    awaits_approval: matches!(status, "needs-interactive-auth" | "needs-okta" | "router-rejected"),
  }
}

/// A feature context whose config names `GATED_ALIAS` as a browser-login host.
fn gated_context() -> (TempDir, Arc<TaskRuntime>) {
  feature_context_with_login_hosts(&[GATED_ALIAS])
}

#[tokio::test]
#[ignore = "integration"]
async fn a_host_awaiting_approval_holds_each_due_fire_as_one_skip_and_the_first_fire_after_approval_runs()
 {
  let (_home, tasks) = gated_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let home = features.config.get().unwrap().charliebot_home.clone();
  set_host_login(&home, gate_verdict("needs-interactive-auth", "2026-06-01T00:00:00+00:00"));
  let root = manager(&features, "gate-root").await.unwrap();
  let node = keyed_child_manager(&features, &root.id, "gate-node").await.unwrap();
  write_prompted_task(
    &home,
    "gated",
    &json!({
      "cron": "* * * * *", "mode": "worker", "enabled": true,
      "timezone": "UTC", "session_id": node.id, "improve_host": GATED_ALIAS,
    }),
  );
  let root_facts = features.store.load_all_facts(&root.id).unwrap().len();
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let log = LogCapture::default();
  let _guard = log.install();

  scheduler.tick_at(utc_at(0, 30)).await.unwrap();
  let skips = skipped_events(&features, &node.id);
  assert_eq!(skips.len(), 1, "{skips:?}");
  let reason = skips[0].get("reason").and_then(CompactValue::as_str).unwrap();
  assert_eq!(reason, format!("host {GATED_ALIAS} is needs-interactive-auth: {GATED_DETAIL}"));
  let gate_lines: Vec<String> = log
    .text()
    .lines()
    .filter(|line| line.contains("scheduled_fire_host_gated"))
    .map(str::to_string)
    .collect();
  assert_eq!(gate_lines.len(), 1, "one host-check line for the held fire: {gate_lines:?}");
  assert!(
    gate_lines[0].contains("task=\"gated\"") && gate_lines[0].contains("held=true"),
    "{gate_lines:?}"
  );
  assert_eq!(round_count(&features, &node.id), 0, "a held fire starts no worker");
  assert_eq!(host_probe_count(&home, GATED_ALIAS), 1);
  assert_eq!(
    features.store.load_all_facts(&root.id).unwrap().len(),
    root_facts,
    "the holder is not woken"
  );

  // The next due minute is held again: one more skip, still no worker.
  scheduler.tick_at(utc_at(1, 30)).await.unwrap();
  assert_eq!(skipped_events(&features, &node.id).len(), 2);
  assert_eq!(round_count(&features, &node.id), 0);

  // Approval lands: the next due minute probes ok, reaches the bound session and records no skip.
  set_host_login(&home, gate_verdict("ok", "2026-06-01T00:02:10+00:00"));
  scheduler.tick_at(utc_at(2, 30)).await.unwrap();
  assert_eq!(
    skipped_events(&features, &node.id).len(),
    2,
    "the fire that approval unblocks records no skip"
  );
  let text = log.text();
  let last_gate_line =
    text.lines().rfind(|line| line.contains("scheduled_fire_host_gated")).unwrap_or_default();
  assert!(last_gate_line.contains("held=false"), "{last_gate_line}");
  assert_eq!(round_count(&features, &node.id), 0, "a prompt fire starts no worker");
  let inputs = pending_inputs(&tasks, &node.id);
  assert_eq!(inputs.len(), 1, "the unblocked fire reaches the bound session: {inputs:?}");
}

#[tokio::test]
#[ignore = "integration"]
async fn an_unreachable_host_runs_the_fire_so_its_failure_reports_as_before() {
  let (_home, tasks) = gated_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let home = features.config.get().unwrap().charliebot_home.clone();
  set_host_login(&home, gate_verdict("unreachable", "2026-06-01T00:00:00+00:00"));
  let node = keyed_manager(&features, "gate-unreachable-node").await.unwrap();
  write_prompted_task(
    &home,
    "unreachable",
    &json!({
      "cron": "* * * * *", "mode": "worker", "enabled": true,
      "timezone": "UTC", "session_id": node.id, "improve_host": GATED_ALIAS,
    }),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick_at(utc_at(0, 30)).await.unwrap();
  scheduler.wait_for_handlers().await;
  assert!(skipped_events(&features, &node.id).is_empty());
  assert_eq!(round_count(&features, &node.id), 0, "a prompt fire starts no worker");
  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the fire reaches the bound session");
}

#[tokio::test]
async fn a_probe_that_errors_records_no_skip_and_starts_no_worker() {
  let (_home, tasks) = gated_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let home = features.config.get().unwrap().charliebot_home.clone();
  let node = keyed_manager(&features, "gate-error-node").await.unwrap();
  write_prompted_task(
    &home,
    "probe-error",
    &json!({
      "cron": "* * * * *", "mode": "worker", "enabled": true,
      "timezone": "UTC", "session_id": node.id, "improve_host": GATED_ALIAS,
    }),
  );
  // No verdict is set, so the stub's probe errors, as the real probe does for an alias the ssh config lacks.
  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(utc_at(0, 30)).await.unwrap();
  assert_eq!(host_probe_count(&home, GATED_ALIAS), 1);
  assert!(skipped_events(&features, &node.id).is_empty(), "an errored probe records no skip");
  assert_eq!(round_count(&features, &node.id), 0, "an errored probe starts no worker");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_task_without_an_improve_host_and_a_handler_task_probe_no_host() {
  let (_home, tasks) = gated_context();
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let home = features.config.get().unwrap().charliebot_home.clone();
  set_host_login(&home, gate_verdict("needs-okta", "2026-06-01T00:00:00+00:00"));
  let (_task, plain) = held_worker_task(&tasks, "plain").await;
  let handled = manager(&features, "handled-node").await.unwrap();
  write_task(
    &home,
    "handled",
    &json!({
      "cron": "* * * * *", "handler": "synthetic_handler", "enabled": true,
      "timezone": "UTC", "session_id": handled.id,
    }),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick_at(utc_at(0, 30)).await.unwrap();
  scheduler.wait_for_handlers().await;
  assert_eq!(host_probe_count(&home, GATED_ALIAS), 0, "no task of these names the host");
  assert!(skipped_events(&features, &handled.id).is_empty());
  assert_eq!(
    handler_results(&features, &handled.id),
    1,
    "the handler runs despite the host's wait"
  );
  assert_eq!(
    pending_inputs(&tasks, &plain.id).len(),
    1,
    "the plain fire reaches its bound session"
  );
}

/// A manual fire refuses a prompt checkout behind its origin, with both SHAs named, and runs one whose HEAD is origin's
/// `main`. The refused fire queues no trigger input.
#[tokio::test]
#[ignore = "integration"]
async fn a_run_now_refuses_a_prompt_checkout_behind_origin_and_runs_one_at_origin_main() {
  let _git_lock = GIT_PROGRAM_LOCK.lock().await;
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let (checkout_dir, origin, checkout) = origin_and_checkout();
  let prompt = checkout.join("nightly.md");
  std::fs::write(&prompt, "Review the diff.\n").unwrap();
  let session_id = bind_prompt_task(home.path(), &tasks, "run-now-fresh", &prompt).await;
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  let triggers = || {
    features
      .store
      .load_chat_events_sync(&session_id)
      .unwrap()
      .iter()
      .filter(|event| event["type"].as_str() == Some(event_types::SCHEDULED_TRIGGER))
      .count()
  };

  scheduler.run_now("run-now-fresh").await.ok().expect("a checkout at origin/main runs");
  let admitted = triggers();
  assert_eq!(admitted, 1, "the fresh fire queues its trigger input");

  let head = checkout_head(&checkout);
  let tip = advance_origin(checkout_dir.path(), &origin);
  match scheduler.run_now("run-now-fresh").await {
    Err(RunError::Failed(reason)) => {
      assert!(reason.contains(&head) && reason.contains(&tip), "{reason}");
      assert!(reason.contains("origin/main"), "{reason}");
    }
    _ => panic!("a manual fire of a stale prompt checkout is refused"),
  }
  assert_eq!(triggers(), admitted, "the refused fire queues no trigger input");
}

/// A task file that stops loading is told once in the session it names, which turns unread and wakes. A file whole again
/// at the next tick is not told, and a file that names no session is told in the default manager's.
#[tokio::test]
async fn a_task_file_that_stops_loading_is_told_once_in_the_session_it_names() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let turns = crate::test_support::record_turns(&tasks);
  let path = write_task(
    home.path(),
    "breaking",
    &json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":false}),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.tick().await.unwrap();
  let whole = std::fs::read_to_string(&path).unwrap();
  let binding: Value = serde_yaml::from_str(&whole).unwrap();
  let session_id = binding["session_id"].as_str().unwrap();
  let broken = whole.replace("enabled: false", "enabled: synthetic-secret-value");
  let unread =
    || async { features.store.get_session(session_id).await.unwrap().unwrap().has_unread };

  std::fs::write(&path, &broken).unwrap();
  scheduler.tick().await.unwrap();
  std::fs::write(&path, &whole).unwrap();
  scheduler.tick().await.unwrap();
  assert!(posted_errors(&features, session_id).is_empty(), "one broken tick is not told");
  assert!(!unread().await);

  std::fs::write(&path, &broken).unwrap();
  for _ in 0..3 {
    scheduler.tick().await.unwrap();
  }
  let errors = posted_errors(&features, session_id);
  assert_eq!(errors.len(), 1, "{errors:?}");
  assert!(errors[0].contains("'breaking' does not run"), "{errors:?}");
  assert!(errors[0].contains(&path.display().to_string()), "{errors:?}");
  assert!(errors[0].contains("expected a boolean"), "{errors:?}");
  assert!(!errors[0].contains("synthetic-secret-value"), "{errors:?}");
  assert!(unread().await);
  let wakes = turns.turns();
  assert_eq!(wakes.len(), 1, "the break wakes the session it names once");
  assert_eq!(wakes[0].session_id, session_id);
  let detected = wakes[0].input_ids[0].strip_prefix("broken-task:breaking:").unwrap();
  assert!(wakes[0].contents[0].starts_with(&format!("At {detected}, ")));
  assert_eq!(wakes[0].contents.as_slice(), [errors[0].clone()]);

  std::fs::write(&path, &whole).unwrap();
  scheduler.tick().await.unwrap();
  std::fs::write(&path, whole.replace("enabled: false", "enabled: 87654321")).unwrap();
  scheduler.tick().await.unwrap();
  scheduler.tick().await.unwrap();
  assert_eq!(posted_errors(&features, session_id).len(), 2, "a second break is told again");
  assert_eq!(turns.turns().len(), 2, "a second break wakes the session again");

  assert!(!posted_errors(&features, session_id)[1].contains("87654321"));
  std::fs::write(&path, "cron: [unclosed\n").unwrap();
  std::fs::write(path.with_file_name("unreadable.yaml"), "cron: [unclosed\n").unwrap();
  scheduler.tick().await.unwrap();
  scheduler.tick().await.unwrap();
  let manager = crate::default_manager::default_manager_session_id();
  let errors = posted_errors(&features, &manager);
  assert!(
    errors.iter().any(|error| error.contains("'unreadable' does not run")),
    "a file that names no session is told to the default manager: {errors:?}"
  );
}

/// A task seen before its first due minute runs that fire at the next start when the server was away at the minute. A
/// task first seen after an occurrence does not run it.
#[tokio::test]
async fn a_first_run_missed_while_the_server_is_away_is_caught_up_once() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let task =
    json!({"cron":"0 8 * * *","handler":"synthetic_handler","enabled":true,"timezone":"UTC"});
  let seen = write_task(home.path(), "seen-early", &task);
  let at = |hour| Utc.with_ymd_and_hms(2026, 1, 5, hour, 30, 0).unwrap();

  CronScheduler::new(Arc::clone(&tasks), FireRuns::default()).tick_at(at(7)).await.unwrap();
  let new = write_task(home.path(), "seen-late", &task);
  let next = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  for hour in [9, 10] {
    next.tick_at(at(hour)).await.unwrap();
    next.wait_for_handlers().await;
  }

  let session = |path: &Path| {
    let binding: Value = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    binding["session_id"].as_str().unwrap().to_string()
  };
  assert_eq!(handler_results(&features, &session(&seen)), 1);
  assert_eq!(handler_results(&features, &session(&new)), 0);
}
