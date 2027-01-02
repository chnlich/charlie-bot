//! The bound round's child is readable at the launch that follows its creation. `delegate_bound_round` creates the child,
//! registers its run under the control lock, releases the lock, and then launches; the launch reads the child first.

use charliebot_store::control_events;
use charliebot_store::metadata::{TaskProfile, TaskSpec};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{CreateTask, StoreResult, TaskCaller};
use serde_json::Map;

use crate::test_fixtures;

fn bound_run_record(session_id: &str, run_id: String) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: run_id,
    session_id: session_id.to_string(),
    kind: RunKind::Work,
    input_event_ids: Vec::new(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: Some("fable".to_string()),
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
  }
}

/// The launch of a bound round's run, standing in for the adapter's launch: it reads the child's metadata first, as
/// `execute_run_with_prompt` does.
async fn stub_launch(
  features: &charliebot_services::FeatureContext,
  child_id: &str,
) -> StoreResult<String> {
  let meta = features.store.load_task_meta(child_id).await?;
  Ok(meta.id)
}

#[tokio::test]
async fn bound_round_child_metadata_visible_at_launch() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let parent = test_fixtures::manager_session(
    features,
    "bound-round-parent",
    "fable",
    None,
    "claude-bound-parent",
  )
  .await;
  let round_request = "bound-round-request";
  let task_spec =
    TaskSpec { goal: "Synthetic bound round goal".to_string(), ..TaskSpec::default() };

  // The order of `routes::delegate_bound_round`: create, then register the run, then release the lock, then launch.
  let caller = TaskCaller::Agent { session_id: parent.id.clone() };
  let create = CreateTask {
    request_id: round_request.to_string(),
    task_parent_id: Some(parent.id.clone()),
    profile: TaskProfile::Worker,
    task: Some(task_spec),
    name: None,
    backend: Some("fable".to_string()),
    group: None,
    session_id: None,
  };
  // Staged before the lock, as the route does.
  let prepared = features.store.prepare_task_create(&create, &caller).unwrap();
  let guard = features.store.control_lock().await;
  let child = features
    .store
    .create_prepared_task_locked(&guard, create, caller, Map::new(), prepared)
    .await
    .unwrap();
  let run_id = control_events::stable_run_id(&child.id, &format!("{round_request}:work"));
  features
    .store
    .register_run_locked(
      &guard,
      &child.id,
      bound_run_record(&child.id, run_id),
      Some("Synthetic bound round goal"),
    )
    .await
    .unwrap();
  drop(guard);

  let launched = stub_launch(features, &child.id).await.unwrap();
  assert_eq!(launched, child.id);
}
