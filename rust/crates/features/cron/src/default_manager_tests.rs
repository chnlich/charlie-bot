use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_core::run_kind::RunKind;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::turn::{DELIVERY_FULL, SCOPE_NODE, TurnContribution};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{CreateTask, StoreResult, StructuralBlockers, TaskCaller};
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::{Map, Value, json};

use crate::default_manager::{self, DEFAULT_GROUP, DEFAULT_MANAGER_NAME, default_manager_session_id};
use crate::fire_runs::FireRuns;
use crate::loader;
use crate::scheduler::CronScheduler;
use crate::test_support::{
  archive_task, checkout_at, feature_context, feature_context_without_backends, repo_root, write_task,
};
use crate::turn::CronTurnContribution;

const STORAGE_COOL: &str = "storage-cool";
const MEMORY_CURATOR: &str = "memory-curator";

fn scheduler_over(tasks: &Arc<TaskRuntime>) -> CronScheduler {
  CronScheduler::new(Arc::clone(tasks), FireRuns::default())
}

/// Writes the cron host file of a default task, bound to `session_id` when it is given.
fn write_default_task(home: &Path, name: &str, enabled: bool, session_id: Option<&str>) -> PathBuf {
  let mut body = json!({"cron": "30 4 * * *", "handler": "synthetic_handler", "enabled": enabled, "timezone": "UTC"});
  if let Some(session_id) = session_id {
    body["session_id"] = json!(session_id);
  }
  write_task(home, name, &body)
}

/// The session a task file binds, or `None` while the file holds none.
fn bound_session(path: &Path) -> Option<String> {
  let body: Value = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
  body.get("session_id").and_then(Value::as_str).map(str::to_string)
}

/// A root session in `group`, or under `parent_id`, created by the operator.
async fn session_in(
  features: &FeatureContext,
  request_id: &str,
  parent_id: Option<&str>,
  group: Option<&str>,
) -> SessionMetadata {
  features
    .store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: parent_id.map(str::to_string),
        profile: TaskProfile::Manager,
        task: None,
        name: Some(request_id.to_string()),
        backend: None,
        group: group.map(str::to_string),
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .unwrap()
}

/// Whether a tick over the host's current cron files would reconcile.
async fn needs_reconcile(tasks: &Arc<TaskRuntime>) -> bool {
  let cfg = tasks.features.config.get().unwrap();
  let snapshot = loader::load_snapshot(&tasks.features, &cfg).unwrap();
  default_manager::tick_needs_reconcile(&tasks.features, &cfg, &snapshot.tasks).await.unwrap()
}

async fn parent_of(features: &FeatureContext, session_id: &str) -> Option<String> {
  features.store.get_session(session_id).await.unwrap().unwrap().task_parent_id
}

/// A guard that reports one pending input on every node, as a busy session does.
struct BusyNodes;

impl StructuralBlockers for BusyNodes {
  fn pending_input_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
    Ok(vec!["a pending input".to_string()])
  }

  fn undelivered_report_blockers(&self, _session_id: &str) -> StoreResult<Vec<String>> {
    Ok(Vec::new())
  }
}

#[tokio::test]
async fn startup_creates_the_manager_in_the_default_group_and_binds_default_tasks_under_it_once() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let path = write_default_task(home.path(), STORAGE_COOL, true, None);
  let scheduler = scheduler_over(&tasks);

  scheduler.reconcile_default_manager().await.unwrap();

  let manager_id = default_manager_session_id();
  let manager_meta = features.store.get_session(&manager_id).await.unwrap().unwrap();
  assert_eq!(manager_meta.name, DEFAULT_MANAGER_NAME);
  assert_eq!(manager_meta.group.as_deref(), Some(DEFAULT_GROUP));
  assert_eq!(manager_meta.profile, TaskProfile::Manager);
  assert_eq!(manager_meta.task_parent_id, None);
  let child = bound_session(&path).expect("the unbound default task binds at startup");
  assert_eq!(parent_of(&features, &child).await.as_deref(), Some(manager_id.as_str()));

  scheduler.reconcile_default_manager().await.unwrap();

  assert_eq!(bound_session(&path).as_deref(), Some(child.as_str()));
  let named = features.store.list_sessions(None, None, None).unwrap().rows;
  assert_eq!(named.iter().filter(|meta| meta.name == DEFAULT_MANAGER_NAME).count(), 1);
}

#[tokio::test]
async fn a_tick_creates_the_manager_when_no_cron_tasks_are_loaded() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let scheduler = scheduler_over(&tasks);

  scheduler.tick_at(chrono::Utc::now()).await.unwrap();

  assert_eq!(features.store.task_state(&default_manager_session_id()).unwrap(), "open");
}

#[tokio::test]
async fn a_tick_refreshes_a_late_backend_before_creating_the_manager() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let backend = features.config.get().unwrap().backends.new_session_backend().unwrap();
  let task_path = write_default_task(home.path(), STORAGE_COOL, false, None);
  // Model a store built before the current config exposed its new-session backend.
  features.store.refresh_new_session_backend(None);
  let scheduler = scheduler_over(&tasks);

  scheduler.tick_at(chrono::Utc::now()).await.unwrap();

  let manager = features.store.get_session(&default_manager_session_id()).await.unwrap().unwrap();
  assert_eq!(manager.backend, backend);
  let child = bound_session(&task_path).expect("the newly admitted default task binds");
  assert_eq!(parent_of(&features, &child).await.as_deref(), Some(manager.id.as_str()));
}

#[tokio::test]
async fn a_host_with_every_default_task_disabled_gets_the_manager_and_keeps_the_disabled_bindings() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let pre_bound = session_in(&features, "pre-bound-root", None, None).await;
  write_default_task(home.path(), STORAGE_COOL, false, Some(&pre_bound.id));
  let scheduler = scheduler_over(&tasks);

  scheduler.reconcile_default_manager().await.unwrap();

  let manager_meta = features.store.get_session(&default_manager_session_id()).await.unwrap().unwrap();
  assert_eq!(manager_meta.group.as_deref(), Some(DEFAULT_GROUP));
  assert_eq!(parent_of(&features, &pre_bound.id).await, None);
}

#[tokio::test]
async fn a_default_task_admitted_after_startup_binds_under_the_manager_on_the_next_reconcile() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let scheduler = scheduler_over(&tasks);
  scheduler.reconcile_default_manager().await.unwrap();
  let path = write_default_task(home.path(), STORAGE_COOL, true, None);

  scheduler.reconcile_default_manager().await.unwrap();

  let child = bound_session(&path).expect("the admitted default task binds");
  assert_eq!(parent_of(&features, &child).await.as_deref(), Some(default_manager_session_id().as_str()));
}

#[tokio::test]
async fn an_upgrade_adopts_enabled_root_default_sessions_and_leaves_the_others_in_place() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let scheduler = scheduler_over(&tasks);
  scheduler.reconcile_default_manager().await.unwrap();
  let manager_id = default_manager_session_id();
  let ungrouped = session_in(&features, "ungrouped-root", None, None).await;
  let in_default_group = session_in(&features, "default-group-root", None, Some(DEFAULT_GROUP)).await;
  let in_custom_group = session_in(&features, "custom-group-root", None, Some("Work")).await;
  let other_manager = session_in(&features, "other-manager", None, None).await;
  let under_other = session_in(&features, "under-other-manager", Some(&other_manager.id), None).await;
  let disabled = session_in(&features, "disabled-root", None, None).await;
  let storage = write_default_task(home.path(), STORAGE_COOL, true, Some(&ungrouped.id));
  let curator = write_default_task(home.path(), MEMORY_CURATOR, true, Some(&in_default_group.id));
  write_default_task(home.path(), "host-auth-login-check", true, Some(&in_custom_group.id));
  write_default_task(home.path(), "run-log-compaction", true, Some(&under_other.id));
  write_default_task(home.path(), "disabled-default", false, Some(&disabled.id));
  let storage_before = std::fs::read_to_string(&storage).unwrap();
  let curator_before = std::fs::read_to_string(&curator).unwrap();

  assert!(needs_reconcile(&tasks).await);
  scheduler.reconcile_default_manager().await.unwrap();

  assert_eq!(parent_of(&features, &ungrouped.id).await.as_deref(), Some(manager_id.as_str()));
  assert_eq!(parent_of(&features, &in_default_group.id).await.as_deref(), Some(manager_id.as_str()));
  assert_eq!(parent_of(&features, &in_custom_group.id).await, None);
  assert_eq!(parent_of(&features, &under_other.id).await.as_deref(), Some(other_manager.id.as_str()));
  assert_eq!(parent_of(&features, &disabled.id).await, None);
  assert_eq!(std::fs::read_to_string(&storage).unwrap(), storage_before, "the task file is not rewritten");
  assert_eq!(std::fs::read_to_string(&curator).unwrap(), curator_before, "the task file is not rewritten");
  assert!(!needs_reconcile(&tasks).await, "a reconciled host needs no further reconcile");
}

#[tokio::test]
async fn an_archived_enabled_root_default_session_is_not_adopted_and_does_not_spin_the_tick() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let scheduler = scheduler_over(&tasks);
  scheduler.reconcile_default_manager().await.unwrap();
  let archived = session_in(&features, "archived-root", None, None).await;
  archive_task(&features, &archived.id).await;
  write_default_task(home.path(), STORAGE_COOL, true, Some(&archived.id));

  assert!(!needs_reconcile(&tasks).await, "an archived session is not adoptable");
  scheduler.reconcile_default_manager().await.unwrap();

  assert_eq!(parent_of(&features, &archived.id).await, None);
  assert_eq!(features.store.task_state(&archived.id).unwrap(), "archived");
  assert!(!needs_reconcile(&tasks).await);
}

#[tokio::test]
async fn a_hand_archived_manager_with_the_same_name_stays_archived_and_the_default_manager_opens() {
  let (_home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let hand_made = features
    .store
    .create_task(
      CreateTask {
        request_id: "hand-made-manager".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some(DEFAULT_MANAGER_NAME.to_string()),
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .unwrap();
  archive_task(&features, &hand_made.id).await;

  scheduler_over(&tasks).reconcile_default_manager().await.unwrap();

  assert_eq!(features.store.task_state(&hand_made.id).unwrap(), "archived");
  assert_eq!(features.store.task_state(&default_manager_session_id()).unwrap(), "open");
}

#[tokio::test]
async fn a_user_archived_default_manager_is_not_unarchived_and_reconcile_still_returns() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let scheduler = scheduler_over(&tasks);
  scheduler.reconcile_default_manager().await.unwrap();
  archive_task(&features, &default_manager_session_id()).await;
  write_default_task(home.path(), STORAGE_COOL, true, None);

  scheduler.reconcile_default_manager().await.unwrap();

  assert_eq!(features.store.task_state(&default_manager_session_id()).unwrap(), "archived");
}

#[tokio::test]
async fn a_host_without_a_backend_for_new_sessions_skips_the_manager_without_failing_startup() {
  let (_home, tasks) = feature_context_without_backends();
  let features = Arc::clone(&tasks.features);

  scheduler_over(&tasks).reconcile_default_manager().await.unwrap();

  assert!(features.store.get_session(&default_manager_session_id()).await.unwrap().is_none());
}

#[tokio::test]
async fn a_busy_adoption_is_refused_and_a_later_idle_reconcile_adopts_it() {
  let (home, tasks) = feature_context();
  let features = Arc::clone(&tasks.features);
  let scheduler = scheduler_over(&tasks);
  scheduler.reconcile_default_manager().await.unwrap();
  let root = session_in(&features, "busy-root", None, None).await;
  write_default_task(home.path(), STORAGE_COOL, true, Some(&root.id));
  let manager_id = default_manager_session_id();

  default_manager::adopt(&features, &manager_id, STORAGE_COOL, &root.id, &BusyNodes).await.unwrap();
  assert_eq!(parent_of(&features, &root.id).await, None, "a busy session does not move");

  scheduler.reconcile_default_manager().await.unwrap();
  assert_eq!(parent_of(&features, &root.id).await.as_deref(), Some(manager_id.as_str()));
}

#[tokio::test]
async fn the_manager_instructions_reach_only_the_manager_turn() {
  let (_home, tasks) = feature_context();
  let cfg = tasks.features.config.get().unwrap();
  let repo: RepoRoot = checkout_at(&repo_root());
  let contribution = CronTurnContribution;
  let manager_meta = SessionMetadata::new(default_manager_session_id(), "", TaskProfile::Manager);
  let child_meta = SessionMetadata::new("some-cron-child", "", TaskProfile::Manager);

  let segments = contribution.instruction_segments(&manager_meta, RunKind::ManagerTurn.as_str(), &cfg, &repo).unwrap();
  assert_eq!(segments.len(), 1);
  assert!(segments[0].text.contains("CharlieBot Manager"));
  assert_eq!(segments[0].delivery, DELIVERY_FULL);
  assert_eq!(segments[0].sources[0].scope, SCOPE_NODE);
  assert_eq!(segments[0].sources[0].source_ref, "prompts/cron/charliebot_manager.md");
  assert_eq!(segments[0].sources[0].source_session_id.as_deref(), Some(default_manager_session_id().as_str()));

  assert!(
    contribution.instruction_segments(&child_meta, RunKind::ManagerTurn.as_str(), &cfg, &repo).unwrap().is_empty(),
    "another manager's turn gets none"
  );
  assert!(
    contribution.instruction_segments(&manager_meta, RunKind::Work.as_str(), &cfg, &repo).unwrap().is_empty(),
    "a non-manager turn of the manager gets none"
  );
}
