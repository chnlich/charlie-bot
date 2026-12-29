//! A scheduled step that declares a stop, and the two-step leaf the step tests share.

use std::sync::Arc;
use std::time::Duration;

use charliebot_core::event_types;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::{SessionMetadata, TaskApprover, TaskProfile, TaskSpec};
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};
use charliebot_store::write_faults;
use charliebot_store::{CompactValue, CreateTask, TaskCaller};
use charliebot_tasks::test_support::recovery_support::task_spec_markdown;
use serde_json::Map;

use super::{reconcile_bound_firing, register_step_run};
use crate::config::{ScheduledTaskConfig, StepConfig, TaskMode};
use crate::test_support::{feature_context, manager};

/// A manager, its worker leaf and the two-step task the leaf's firing chains.
pub(super) async fn two_step_leaf(
  features: &Arc<FeatureContext>,
) -> (SessionMetadata, SessionMetadata, ScheduledTaskConfig) {
  let parent = manager(features, "synthetic-step-spec-parent").await.unwrap();
  let leaf = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-step-spec-leaf".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec {
          goal: "synthetic scheduled steps".to_string(),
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
        name: Some("Synthetic scheduled steps".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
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
  (parent, leaf, task)
}

/// A step that declares a stop ends its chain with one `blocked` report: no later step runs.
#[tokio::test]
async fn a_step_that_declares_a_stop_ends_the_chain_blocked() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let (parent, leaf, task) = two_step_leaf(&features).await;
  let adapter = Arc::clone(&tasks.adapter);
  let tree = charliebot_tasks::recovery::sequence_tree(&features, &adapter).unwrap();

  let firing = "2026-10-21T03:00:00-07:00";
  let run = register_step_run(
    &tree,
    &leaf.id,
    &task,
    firing,
    0,
    "synthetic",
    "synthetic",
    Some("synthetic-model"),
    None,
  )
  .await
  .unwrap();
  let run_dir = features.store.run_dir(&leaf.id, &run.id);
  std::fs::create_dir_all(&run_dir).unwrap();
  std::fs::write(
    run_dir.join(charliebot_store::run_conclusion::REPORT_FILE_NAME),
    "BLOCKED: approve the login",
  )
  .unwrap();
  {
    let guard = features.store.control_lock().await;
    features
      .store
      .record_finish_locked(
        guard,
        &leaf.id,
        &run.id,
        RunOutcome { exit_code: Some(0), ..RunOutcome::new(RunOutcomeKind::Success) },
      )
      .await
      .unwrap();
  }
  for _ in 0..2 {
    reconcile_bound_firing(&tasks, &task, &parent, &tree, firing, &leaf.id).await.unwrap();
  }
  let reports = features
    .store
    .load_all_facts(&parent.id)
    .unwrap()
    .into_iter()
    .filter(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::CHILD_REPORT)
    })
    .map(|event| event.to_value())
    .collect::<Vec<_>>();
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["outcome"], "blocked");
  assert!(reports[0]["summary"].as_str().unwrap().contains("approve the login"));
  assert_eq!(features.store.list_run_records_sync(&leaf.id).unwrap().len(), 1);
  assert_ne!(features.store.task_state(&leaf.id).unwrap(), "open");
}

/// A step whose end is still being recorded has its fact and no exit code: the chain waits for the record and starts
/// the next step.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_being_recorded_as_finished_still_starts_the_next_step() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let (parent, leaf, task) = two_step_leaf(&features).await;
  let adapter = Arc::clone(&tasks.adapter);
  let tree = charliebot_tasks::recovery::sequence_tree(&features, &adapter).unwrap();
  let firing = "2026-10-21T03:00:00-07:00";
  let run = register_step_run(
    &tree,
    &leaf.id,
    &task,
    firing,
    0,
    "synthetic",
    "synthetic",
    Some("synthetic-model"),
    None,
  )
  .await
  .unwrap();
  let store = &features.store;
  let hold = write_faults::hold_append_syncs(store, &store.chat_events_path(&leaf.id));
  let finish = tokio::spawn({
    let (features, leaf, run) = (Arc::clone(&features), leaf.id.clone(), run.id.clone());
    let outcome = RunOutcome { exit_code: Some(0), ..RunOutcome::new(RunOutcomeKind::Success) };
    async move { features.store.record_finish(&leaf, &run, outcome).await.unwrap() }
  });
  while !hold.reached() {
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
  assert!(store.run_has_terminal_outcome(&leaf.id, &run.id).unwrap());
  assert!(store.read_run_sync(&leaf.id, &run.id).unwrap().unwrap().ended_at.is_none());
  assert!(
    crate::rounds::leaf_has_live_run(
      &features,
      &leaf.id,
      &task,
      &features.config.get().unwrap(),
      "synthetic"
    )
    .unwrap()
  );

  let chain = reconcile_bound_firing(&tasks, &task, &parent, &tree, firing, &leaf.id);
  tokio::pin!(chain);
  tokio::select! {
    _ = &mut chain => panic!("the chain decided before the record"),
    () = async {
      while !write_faults::run_lock_waited(store, &leaf.id, &run.id) {
        tokio::time::sleep(Duration::from_millis(5)).await;
      }
    } => {}
  }
  drop(hold);
  chain.await.unwrap();

  finish.await.unwrap();
  assert_eq!(store.list_run_records_sync(&leaf.id).unwrap().len(), 2, "the next step registered");
  assert_eq!(store.task_state(&leaf.id).unwrap(), "open");
}
