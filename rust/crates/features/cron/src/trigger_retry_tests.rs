//! Tests of the retry of a scheduled fire whose bound turn ended on a quota error (`trigger_retry`).

use std::sync::Arc;

use charliebot_agents::quota_ledger::CooldownReason;
use charliebot_core::event_types;
use charliebot_core::test_support::LogCapture;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::lost_turn::LostTurn;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{
  LAST_RUN_STATUS, SessionMetadata, TASK_SCHEDULE_SLOTS, TaskApprover, TaskProfile, TaskSpec,
  UtcDateTime,
};
use charliebot_store::{CreateTask, TaskCaller};
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::fire_runs::FireRuns;
use crate::scheduler::CronScheduler;
use crate::test_support::{
  auto_manager, feature_context_with_auto, install_execution, write_prompted_task,
};
use crate::trigger_retry;
use charliebot_store::cron_ids::{RETRY_SUFFIX, parse_firing_ref};
use charliebot_tasks::task_runtime::TaskRuntime;

const TASK: &str = "trigger-retry";

/// The trigger inputs of `session_id` that are queued and not yet claimed.
fn pending_inputs(tasks: &Arc<TaskRuntime>, session_id: &str) -> Vec<CompactValue> {
  tasks.dispatch.pending_inputs(session_id).unwrap()
}

/// The persisted events of `session_id` whose type is `event_type`.
fn events_of_type(
  features: &FeatureContext,
  session_id: &str,
  event_type: &str,
) -> Vec<CompactValue> {
  features
    .store
    .load_all_facts(session_id)
    .unwrap()
    .into_iter()
    .filter(|event| event.get("type").and_then(CompactValue::as_str) == Some(event_type))
    .collect()
}

/// The scheduled-trigger inputs of `session_id` that a retry admitted.
fn retry_inputs(features: &FeatureContext, session_id: &str) -> Vec<CompactValue> {
  events_of_type(features, session_id, event_types::SCHEDULED_TRIGGER)
    .into_iter()
    .filter(|event| {
      event.get("id").and_then(CompactValue::as_str).is_some_and(|id| id.ends_with(":retry"))
    })
    .collect()
}

/// One value of the task's schedule slot on `meta`.
fn task_slot(meta: &SessionMetadata, key: &str) -> Option<Value> {
  meta.extra.get(TASK_SCHEDULE_SLOTS)?.get(TASK)?.get(key).cloned()
}

/// A manager bound to the one-member pool `auto` on `member-a`, with a prompted task bound to it in `timezone` that never
/// falls due in these tests (yearly), so only the tests' own fires and retries run.
async fn bound_task(tasks: &Arc<TaskRuntime>, timezone: &str) -> SessionMetadata {
  let features = Arc::clone(&tasks.features);
  let node = auto_manager(&features, "trigger-retry-node", "member-a").await.unwrap();
  let home = features.config.get().unwrap().charliebot_home.clone();
  write_prompted_task(
    &home,
    TASK,
    &json!({
      "cron": "0 0 1 2 *", "mode": "worker", "enabled": true,
      "timezone": timezone, "session_id": node.id,
    }),
  );
  node
}

fn lost_turn(
  node: &SessionMetadata,
  run_id: &str,
  trigger: CompactValue,
  resets_at: Option<UtcDateTime>,
) -> LostTurn {
  LostTurn {
    session_id: node.id.clone(),
    run_id: run_id.to_string(),
    triggers: vec![trigger],
    resets_at,
    reason: "pool 'auto' has no selectable member".to_string(),
  }
}

/// Hold `member-a` out on its quota until `until`.
fn put_out(tasks: &TaskRuntime, until: DateTime<Utc>) {
  let cfg = tasks.features.config.get().unwrap();
  let until = UtcDateTime::from(OffsetDateTime::from_unix_timestamp(until.timestamp()).unwrap());
  tasks
    .pool
    .record_member_failure(
      &cfg,
      "member-a",
      CooldownReason::QuotaError.event_reason(),
      "Claude account pool has no available account",
      Some(until),
    )
    .unwrap();
}

fn utc_whole_second(moment: DateTime<Utc>) -> DateTime<Utc> {
  Utc.timestamp_opt(moment.timestamp(), 0).unwrap()
}

#[tokio::test]
async fn a_fire_on_an_exhausted_pool_waits_for_the_reset_and_records_no_retry() {
  let (_home, tasks) = feature_context_with_auto(&["member-a"]);
  let features = Arc::clone(&tasks.features);
  install_turn_execution(&tasks);
  put_out(&tasks, Utc::now() + Duration::hours(2));
  let node = bound_task(&tasks, "UTC").await;
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());

  scheduler.run_now(TASK).await.ok().expect("the fire is admitted");

  assert_eq!(pending_inputs(&tasks, &node.id).len(), 1, "the trigger input waits");
  assert!(trigger_retry::pending_retry(&features, TASK, &node.id).unwrap().is_none());
  assert!(events_of_type(&features, &node.id, event_types::ASSISTANT_ERROR).is_empty());
  assert_eq!(events_of_type(&features, &node.id, event_types::MODEL_FALLBACK_NOTICE).len(), 1);
}

#[tokio::test]
async fn a_lost_fire_is_retried_once_at_the_reset_and_fails_on_the_second_failure() {
  let log = LogCapture::default();
  let _log_guard = log.install();
  let (_home, tasks) = feature_context_with_auto(&["member-a"]);
  let features = Arc::clone(&tasks.features);
  // No executor: the fire's trigger input stays queued, and the lost turn is handed over below.
  install_execution(&tasks).await;
  let reset = utc_whole_second(Utc::now() + Duration::hours(2));
  let reset_utc =
    UtcDateTime::from(OffsetDateTime::from_unix_timestamp(reset.timestamp()).unwrap());
  let node = bound_task(&tasks, "America/Los_Angeles").await;
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.run_now(TASK).await.ok().expect("the fire is admitted");
  let original = events_of_type(&features, &node.id, event_types::SCHEDULED_TRIGGER);
  assert_eq!(original.len(), 1, "one trigger input: {original:?}");
  trigger_retry::on_lost_turn(
    &features,
    lost_turn(&node, "failed-turn", original[0].clone(), Some(reset_utc)),
  )
  .await
  .unwrap();
  let pending = trigger_retry::pending_retry(&features, TASK, &node.id)
    .unwrap()
    .expect("the lost fire has a retry");
  assert_eq!(pending.resume_at, reset_utc, "the retry resumes at the reset the failure names");
  assert!(retry_inputs(&features, &node.id).is_empty(), "nothing is re-admitted before the reset");

  // Before the reset no retry is admitted; at the reset the same input is admitted once. The retry's turn is lost too,
  // so the fire is recorded as failed.
  scheduler.tick_at(reset - Duration::minutes(1)).await.unwrap();
  assert!(retry_inputs(&features, &node.id).is_empty(), "no retry before the reset");
  scheduler.tick_at(reset).await.unwrap();
  let retries = retry_inputs(&features, &node.id);
  assert_eq!(retries.len(), 1, "the retry is admitted once: {retries:?}");
  // The server log names the admitted retry, deferred with no executor, with the fire's due time: the firing its input id names,
  // without the retry suffix.
  let (_, retried) = parse_firing_ref(&pending.input_id).unwrap();
  let due = retried.strip_suffix(RETRY_SUFFIX).unwrap();
  let text = log.text();
  let lines: Vec<&str> = text
    .lines()
    .filter(|line| {
      line.contains("scheduled_fire_deferred") && line.contains(&format!("due=\"{due}\""))
    })
    .collect();
  assert_eq!(lines.len(), 1, "{text}");
  assert!(lines[0].contains(&format!("task=\"{TASK}\"")), "{text}");
  // The retry carries the fire's input, and the sentence that gives its delay and cause, since it reached the session
  // more than a minute after its due time.
  let retry_content = retries[0].get("content").and_then(CompactValue::as_str).unwrap_or_default();
  let original_content =
    original[0].get("content").and_then(CompactValue::as_str).unwrap_or_default();
  assert!(
    retry_content.starts_with(original_content),
    "the retry carries the fire's input: {retry_content}"
  );
  assert!(
    retry_content
      .contains("after its due time; its largest cause was a retry held by a quota error ("),
    "the retry names its delay and cause: {retry_content}"
  );
  // The retry's line marks it as a retry, and its decided_at is in the task's timezone, not UTC.
  assert!(lines[0].contains("retry=true"), "{text}");
  assert!(lines[0].contains("cause=\"a retry held by a quota error\""), "{text}");
  let decided_at = lines[0]
    .split("decided_at=\"")
    .nth(1)
    .and_then(|rest| rest.split('"').next())
    .unwrap_or_default();
  let offset = DateTime::parse_from_rfc3339(decided_at).unwrap().offset().local_minus_utc();
  assert!(
    offset == -8 * 3600 || offset == -7 * 3600,
    "decided_at is in America/Los_Angeles: {decided_at}"
  );
  assert!(trigger_retry::pending_retry(&features, TASK, &node.id).unwrap().is_none());
  trigger_retry::on_lost_turn(
    &features,
    lost_turn(&node, "failed-retry", retries[0].clone(), None),
  )
  .await
  .unwrap();
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, LAST_RUN_STATUS), Some(json!("failed")));
  let errors = events_of_type(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert!(
    errors.iter().any(|error| error
      .get("content")
      .and_then(CompactValue::as_str)
      .is_some_and(|text| text.contains("its retry failed as well"))),
    "the second failure is recorded with its reason: {errors:?}"
  );

  // A failed retry is never retried again.
  scheduler.tick_at(reset + Duration::minutes(1)).await.unwrap();
  assert_eq!(retry_inputs(&features, &node.id).len(), 1, "no third run");
  assert!(trigger_retry::pending_retry(&features, TASK, &node.id).unwrap().is_none());
}

#[tokio::test]
async fn a_fire_whose_failed_turn_already_started_its_bound_round_is_not_retried() {
  let log = LogCapture::default();
  let _log_guard = log.install();
  let (_home, tasks) = feature_context_with_auto(&["member-a"]);
  let features = Arc::clone(&tasks.features);
  // No executor: the fire's trigger input stays queued, as it does while the turn that claims it has not started.
  install_execution(&tasks).await;
  let node = bound_task(&tasks, "UTC").await;
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.run_now(TASK).await.ok().expect("the fire is admitted");
  let trigger =
    pending_inputs(&tasks, &node.id).into_iter().next().expect("the fire's input is queued");

  // The turn starts the fire's bound round, then ends on the quota error.
  let round = features
    .store
    .create_task(
      CreateTask {
        request_id: format!("cron:{TASK}:2026-11-28T00:00:00+00:00:leaf"),
        task_parent_id: Some(node.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec {
          goal: format!("{TASK} steps"),
          repo_path: None,
          base_branch: None,
          task_type: None,
          keep_worktree: false,
          cold_read: None,
          approver: TaskApprover::User,
          improve_host: None,
          needs_images: false,
          force_push_branch: None,
        }),
        name: Some(format!("{TASK} round")),
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  let lost = LostTurn {
    session_id: node.id.clone(),
    run_id: "failed-turn".to_string(),
    triggers: vec![trigger],
    resets_at: Some(UtcDateTime::now()),
    reason: "pool 'auto' has no selectable member".to_string(),
  };
  trigger_retry::on_lost_turn(&features, lost).await.unwrap();

  assert!(
    trigger_retry::pending_retry(&features, TASK, &node.id).unwrap().is_none(),
    "no retry is recorded"
  );
  assert!(retry_inputs(&features, &node.id).is_empty(), "no retry is admitted");
  let skips = events_of_type(&features, &node.id, event_types::SCHEDULED_RUN_SKIPPED);
  assert_eq!(skips.len(), 1, "the skip reason is recorded: {skips:?}");
  let reason = skips[0].get("reason").and_then(CompactValue::as_str).unwrap();
  assert!(
    reason.contains("already started after the fire") && reason.contains(&round.id),
    "{reason}"
  );
  // The fire was never retried, so its server-log line is not a retry's.
  let skip_lines: Vec<String> = log
    .text()
    .lines()
    .filter(|line| line.contains("scheduled_fire_skipped"))
    .map(str::to_string)
    .collect();
  assert_eq!(skip_lines.len(), 1, "{skip_lines:?}");
  assert!(
    skip_lines[0].contains("retry=false"),
    "a fire superseded before its first turn is not a retry: {skip_lines:?}"
  );
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, LAST_RUN_STATUS), Some(json!("skipped")));
}

/// A turn lost on a 401 hands its fire's trigger to the owner as a quota end does: the retry is recorded once, at the
/// next whole minute when the failure names no reset. A lost turn whose trigger is that retry records the fire as
/// failed, with the reason, and schedules no retry of its own (F2's cron half).
#[tokio::test]
async fn a_lost_turn_on_a_401_retries_once_and_a_retry_lost_as_well_is_recorded_failed() {
  let (_home, tasks) = feature_context_with_auto(&["member-a"]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  let node = bound_task(&tasks, "UTC").await;
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());
  scheduler.run_now(TASK).await.ok().expect("the fire is admitted");
  let trigger =
    pending_inputs(&tasks, &node.id).into_iter().next().expect("the fire's input is queued");

  let lost = LostTurn {
    session_id: node.id.clone(),
    run_id: "refused-turn".to_string(),
    triggers: vec![trigger],
    resets_at: None,
    reason: "API Error: 401 Unauthorized".to_string(),
  };
  trigger_retry::on_lost_turn(&features, lost).await.unwrap();
  let pending = trigger_retry::pending_retry(&features, TASK, &node.id)
    .unwrap()
    .expect("the lost fire has a retry");
  assert!(pending.input_id.ends_with(":retry"), "{pending:?}");
  assert!(pending.resume_at > UtcDateTime::now(), "the retry resumes in the future: {pending:?}");

  // The retry's own turn is lost on the 401 too: the fire is recorded as failed, with the reason, and no second retry
  // is scheduled.
  let retry_trigger = json!({"id": pending.input_id.clone()});
  let lost = LostTurn {
    session_id: node.id.clone(),
    run_id: "refused-retry".to_string(),
    triggers: vec![retry_trigger.into()],
    resets_at: None,
    reason: "API Error: 401 Unauthorized".to_string(),
  };
  trigger_retry::on_lost_turn(&features, lost).await.unwrap();
  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  assert_eq!(task_slot(&meta, LAST_RUN_STATUS), Some(json!("failed")));
  let errors = events_of_type(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert!(
    errors.iter().any(|error| error
      .get("content")
      .and_then(CompactValue::as_str)
      .is_some_and(|text| text.contains("its retry failed as well: API Error: 401"))),
    "the failed retry carries the 401: {errors:?}"
  );
  let pending_now = trigger_retry::pending_retry(&features, TASK, &node.id).unwrap();
  assert_eq!(
    pending_now.map(|retry| retry.input_id),
    Some(pending.input_id),
    "no second retry is scheduled"
  );
}

/// The credentials a fire's turn reads. The production task execution adapter stays installed, so the turn runs as it
/// does in a server.
fn install_turn_execution(tasks: &TaskRuntime) {
  std::fs::write(
    tasks.features.config.get().unwrap().credentials_file(),
    "charliebot:\n  access_key: synthetic-access-key\n",
  )
  .unwrap();
}

/// A steps fire that finds no free model records the run as failed.
#[tokio::test]
async fn a_steps_fire_with_no_free_model_records_failed() {
  let (home, tasks) = feature_context_with_auto(&["member-a"]);
  let features = Arc::clone(&tasks.features);
  install_execution(&tasks).await;
  put_out(&tasks, Utc::now() + Duration::hours(2));
  let node = bound_task(&tasks, "UTC").await;
  let prompt = home.path().join("step.md");
  std::fs::write(
    &prompt,
    charliebot_tasks::test_support::recovery_support::task_spec_markdown("Synthetic step."),
  )
  .unwrap();
  crate::test_support::write_task(
    home.path(),
    "exhausted-steps",
    &serde_json::json!({
      "cron": "0 3 * * *", "session_id": node.id,
      "steps": [{"name": "only", "prompt_file": prompt}],
    }),
  );
  let scheduler = CronScheduler::new(Arc::clone(&tasks), FireRuns::default());

  scheduler.run_now("exhausted-steps").await.ok().expect("the refused fire is reported");

  let meta = features.store.get_session(&node.id).await.unwrap().unwrap();
  let status = &meta.extra[charliebot_store::metadata::TASK_SCHEDULE_SLOTS]["exhausted-steps"]
    [charliebot_store::metadata::LAST_RUN_STATUS];
  assert_eq!(status, "failed");
  let errors = events_of_type(&features, &node.id, event_types::ASSISTANT_ERROR);
  assert_eq!(errors.len(), 1, "{errors:?}");
  assert_eq!(
    errors[0].get(event_types::QUOTA_EXHAUSTED).and_then(CompactValue::as_bool),
    Some(true),
    "{errors:?}"
  );
}
