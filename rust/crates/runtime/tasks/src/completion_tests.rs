use charliebot_core::test_support::{RecordedEvents, install_events};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{ArchiveAuthority, CLOSED_EVENT_ID_FIELD, STOPPED_RUNS_FIELD, TaskCompletion};
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::sequence::{
  QuotaFailure, SequenceBinding, SequenceController, SequenceTree,
};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunRecord};
use charliebot_store::{CreateTask, HistoryWork, StoreError, TaskCaller};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::test_fixtures;

#[test]
fn the_close_answer_field_names_are_the_wire_names() {
  assert_eq!(CLOSED_EVENT_ID_FIELD, "closed_event_id");
  assert_eq!(STOPPED_RUNS_FIELD, "stopped_runs");
}

fn run_record(session_id: &str, run_id: String) -> RunRecord {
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
  }
}

async fn add_runs(
  features: &charliebot_services::hooks::FeatureContext,
  meta: &SessionMetadata,
  count: usize,
) {
  let guard = features.store.control_lock().await;
  for index in 0..count {
    let run = run_record(&meta.id, format!("{}-synthetic-run-{index:03}", meta.id));
    features.store.register_run_locked(&guard, &meta.id, run, None).await.unwrap();
  }
}

/// A close-request replay answers from the node's facts as a scan of the raw history answers, a repeated event id
/// and the lines before a clone start included. It reads no log while the facts are sealed.
#[tokio::test]
async fn a_close_request_replay_answers_from_the_facts_as_the_raw_history_does() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let node =
    test_fixtures::manager_session(features, "replay-node", "fable", None, "claude-replay").await;
  let closed =
    |id: &str, request_id: &str| json!({"id": id, "type": "task_closed", "request_id": request_id});
  let requested = |id: &str, request_id: &str| json!({"id": id, "type": "task_close_requested", "request_id": request_id});
  for event in [
    closed("closed-before-clone", "before-clone"),
    json!({"id": "repeated", "type": "user", "content": "first line with the id"}),
    requested("repeated", "behind-a-repeated-id"),
    json!({"id": "clone", "type": "clone_start"}),
    requested("request-pending", "pending"),
    closed("closed-first", "closed"),
    closed("closed-second", "closed"),
    json!({"type": "task_closed", "request_id": "without-id"}),
  ] {
    features.store.append_chat_event(&node.id, event).await.unwrap();
  }
  let completion = TaskCompletion::new(std::sync::Arc::clone(features));
  let request_ids =
    ["before-clone", "behind-a-repeated-id", "pending", "closed", "without-id", "absent"];
  let scanned: Vec<_> = request_ids
    .iter()
    .map(|request_id| completion.replay_close_request_scanned(&node.id, request_id).unwrap())
    .collect();
  features.store.node_facts(&node.id).unwrap();
  features.store.evict_recovery_history(&node.id);
  let reads = features.store.history_work().file_reads;

  let folded: Vec<_> = request_ids
    .iter()
    .map(|request_id| completion.replay_close_request(&node.id, request_id).unwrap())
    .collect();

  assert_eq!(folded, scanned);
  let statuses: Vec<_> =
    scanned.iter().map(|answer| answer.as_ref().map(|(status, _)| *status)).collect();
  assert_eq!(statuses, [Some(200), Some(202), Some(202), Some(200), Some(200), None]);
  assert_eq!(scanned[3].as_ref().unwrap().1[CLOSED_EVENT_ID_FIELD], "closed-first");
  assert_eq!(
    features.store.history_work().file_reads,
    reads,
    "the sealed facts answer without reading the log"
  );
}

#[tokio::test]
async fn delivery_outcomes_reuse_sealed_facts_for_many_runs() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let parent =
    test_fixtures::manager_session(features, "delivery-parent", "fable", None, "claude-parent")
      .await;
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "delivery-child".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic child".to_string()),
        backend: Some("fable".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  add_runs(features, &parent, 10).await;
  add_runs(features, &child, 5).await;
  for index in 0..4 {
    features
      .store
      .append_chat_event(&parent.id, json!({"type":"user","content":format!("parent-{index}")}))
      .await
      .unwrap();
  }
  for index in 0..2 {
    features
      .store
      .append_chat_event(&child.id, json!({"type":"user","content":format!("child-{index}")}))
      .await
      .unwrap();
  }
  features.store.load_chat_events_shared_sync(&parent.id).unwrap();
  features.store.load_chat_events_shared_sync(&child.id).unwrap();
  // The seal keeps only facts that were folded at eviction, and a task-state read no longer folds them.
  features.store.node_facts(&parent.id).unwrap();
  features.store.node_facts(&child.id).unwrap();
  features.store.evict_recovery_history(&parent.id);
  features.store.evict_recovery_history(&child.id);
  let before: HistoryWork = features.store.history_work();

  let outcomes =
    TaskCompletion::new(std::sync::Arc::clone(features)).delivery_run_outcomes(&parent).unwrap();

  let after = features.store.history_work();
  assert_eq!(outcomes.0.len(), 15);
  // Node-state folds from the tree index also count in `full_folds`; the outcomes read only node facts.
  let facts_folds = (after.full_folds - before.full_folds)
    - (after.node_state_full_folds - before.node_state_full_folds);
  let facts_events = (after.folded_events - before.folded_events)
    - (after.node_state_folded_events - before.node_state_folded_events);
  assert_eq!(facts_folds, 0, "the parent and child facts remain sealed after event-cache eviction");
  assert_eq!(facts_events, 0, "sealed facts avoid refolding either history");
}

/// The close check that archive reads answers from sealed facts, so it reads no whole chat log however large the log
/// grows.
#[tokio::test]
async fn an_archive_close_check_reads_no_log_when_the_log_grows() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let node =
    test_fixtures::manager_session(features, "archive-close-node", "fable", None, "claude-archive")
      .await;
  features
    .store
    .append_chat_event(
      &node.id,
      json!({"id":"large-unrelated-history", "type":"assistant", "content":"x".repeat(256 * 1024)}),
    )
    .await
    .unwrap();
  features
    .store
    .append_chat_event(
      &node.id,
      json!({"id":"closed-unsuccessful", "type":"task_closed", "request_id":"unsuccessful:run-a"}),
    )
    .await
    .unwrap();
  let scan = features.store.scan_live_facts(&node.id).unwrap().expect("the history scan completes");
  assert!(features.store.seal_scanned_facts(&node.id, &scan).unwrap());
  features.store.evict_recovery_history(&node.id);
  let before: HistoryWork = features.store.history_work();

  let answered =
    super::close_request_answered(&features.store, &node.id, "unsuccessful:run-a").unwrap();
  let unanswered =
    super::close_request_answered(&features.store, &node.id, "unsuccessful:run-b").unwrap();

  let after = features.store.history_work();
  assert!(answered);
  assert!(!unanswered);
  assert_eq!(
    after.file_reads - before.file_reads,
    0,
    "the archive's close check reads no whole chat log"
  );
  assert_eq!(
    after.full_folds - before.full_folds,
    0,
    "the archive's close check selects from sealed task facts"
  );
  assert_eq!(
    after.event_history_views - before.event_history_views,
    0,
    "the close check builds no history view"
  );
}

/// The index build walks every session of the home, and a send to any session waits for the control lock. So an archive
/// builds its index while another task still holds the lock, and patches that one index for the rest of the archive.
#[tokio::test]
async fn an_archive_builds_the_tree_index_before_it_takes_the_control_lock() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let store = &tasks.features.store;
  let task = test_fixtures::manager_session(
    &tasks.features,
    "archive-index",
    "fable",
    None,
    "claude-archive",
  )
  .await;
  let completion = TaskCompletion::with_dispatcher(std::sync::Arc::clone(&tasks.features)).0;
  let held = store.control_lock().await;
  let builds = store.task_tree_index_build_count();

  let mut archive = Box::pin(completion.archive_subtree(
    &task.id,
    Some("archive"),
    "done",
    &[],
    &[],
    &ArchiveAuthority::Operator,
  ));
  assert!(futures_util::poll!(archive.as_mut()).is_pending(), "the archive waits for the lock");
  assert_eq!(store.task_tree_index_build_count() - builds, 1, "the index is built during the wait");

  drop(held);
  assert_eq!(archive.await.unwrap(), std::slice::from_ref(&task.id));
  let patched = store.task_tree_snapshot().unwrap();
  assert_eq!(store.task_tree_index_build_count() - builds, 1, "the archive builds no second index");
  store.invalidate_tree_index();
  let rebuilt = store.task_tree_snapshot().unwrap();
  assert_eq!(patched.revision(), rebuilt.revision(), "the patched index equals a rebuilt one");
}

/// A sequence controller whose bound sessions' bindings record each archive duty, so a test sees whether the
/// archive hook ran.
#[derive(Clone, Default)]
struct ArchiveSpy {
  bound: Arc<Mutex<HashSet<String>>>,
  archived: Arc<Mutex<Vec<String>>>,
}

struct SpyBinding {
  session_id: String,
  archived: Arc<Mutex<Vec<String>>>,
}

impl SequenceBinding for SpyBinding {
  fn name(&self) -> &str {
    "archive-spy"
  }

  fn backend_refusal(
    &self,
    _cfg: &CharlieBotConfig,
    _backend: &str,
  ) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  fn on_wake<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _input_events: &'a [Value],
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  fn on_archive<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      self.archived.lock().expect("the spy record is not poisoned").push(self.session_id.clone());
      Ok(())
    })
  }
}

impl SequenceController for ArchiveSpy {
  fn sequence_kind(&self) -> &'static str {
    "archive-spy"
  }

  fn redrive<'a>(
    &'a self,
    _session_id: &'a str,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn launch_context<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    _run: &'a RunRecord,
    _launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(None) })
  }

  fn after_run<'a>(
    &'a self,
    _session_id: &'a str,
    _run: &'a RunRecord,
    _quota: Option<&'a QuotaFailure>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn recover_run<'a>(
    &'a self,
    _session_id: &'a str,
    _run: &'a RunRecord,
    _outcome: Option<&'a str>,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async { Ok(false) })
  }

  fn reconcile_interrupted<'a>(
    &'a self,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }

  fn binding(&self, session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    if !self.bound.lock().expect("the spy bound set is not poisoned").contains(session_id) {
      return None;
    }
    Some(Arc::new(SpyBinding {
      session_id: session_id.to_string(),
      archived: Arc::clone(&self.archived),
    }))
  }

  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }
}

/// An archive whose close fact loses its fsync runs no sequence archive hook, fails the caller and leaves the
/// task open; the retry with the fault spent closes it and runs the hook.
#[tokio::test]
async fn an_archive_whose_close_fact_fsync_fails_runs_no_sequence_hook_and_retries() {
  let home = tempfile::tempdir().unwrap();
  let home_dir = home.path().join("home");
  let spy = ArchiveSpy::default();
  let features = test_fixtures::features_with(
    &home_dir,
    &home_dir,
    &test_fixtures::claude_config(None),
    |hooks| {
      hooks.sequence_controller("archive-spy", Arc::new(spy.clone()))?;
      charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
    },
  );
  let tasks = crate::test_support::task_runtime_over(features);
  let features = &tasks.features;
  let node = test_fixtures::manager_session(
    features,
    "archive-spy-node",
    "fable",
    None,
    "claude-archive-spy",
  )
  .await;
  spy.bound.lock().expect("the spy bound set is not poisoned").insert(node.id.clone());
  features
    .store
    .append_chat_event(&node.id, json!({"type": "user", "content": "sync"}))
    .await
    .unwrap();
  let fault = charliebot_store::write_faults::inject_append_sync_fault(
    &features.store,
    &features.store.chat_events_path(&node.id),
    1,
    5,
  );

  let outcome = tasks
    .completion
    .archive_subtree(&node.id, Some("archive-spy"), "done", &[], &[], &ArchiveAuthority::Operator)
    .await;
  assert!(outcome.is_err(), "the failed close-fact sync fails the archive: {outcome:?}");
  assert!(
    spy.archived.lock().expect("the spy record is not poisoned").is_empty(),
    "the sequence archive hook did not run"
  );
  assert_eq!(features.store.task_state(&node.id).unwrap(), "open");
  drop(fault);

  let archived = tasks
    .completion
    .archive_subtree(&node.id, Some("archive-spy"), "done", &[], &[], &ArchiveAuthority::Operator)
    .await
    .unwrap();
  assert_eq!(archived, std::slice::from_ref(&node.id));
  assert_eq!(*spy.archived.lock().expect("the spy record is not poisoned"), vec![node.id]);
}

#[tokio::test]
async fn restore_chain_loads_no_history_of_a_closed_node() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let parent =
    test_fixtures::manager_session(features, "restore-parent", "fable", None, "claude-parent")
      .await;
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "restore-child".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic restore child".to_string()),
        backend: Some("fable".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  for session_id in [&parent.id, &child.id] {
    features
      .store
      .append_chat_event(
        session_id,
        json!({"id":format!("{session_id}-close"),"type":"task_closed","outcome":"completed"}),
      )
      .await
      .unwrap();
    features.store.node_state(session_id).unwrap();
    features.store.evict_recovery_history(session_id);
  }
  let before: HistoryWork = features.store.history_work();

  let completion = TaskCompletion::new(std::sync::Arc::clone(features));
  let guard = features.store.control_lock().await;
  let (restored, _announcements) = completion
    .restore_chain_locked(
      &guard,
      &child.id,
      "restore-count",
      charliebot_store::control_events::ACTOR_USER,
      "synthetic restore",
    )
    .await
    .unwrap();
  drop(guard);

  let after = features.store.history_work();
  assert_eq!(restored, [parent.id.clone(), child.id.clone()]);
  assert_eq!(
    after.event_history_views - before.event_history_views,
    0,
    "the restore reads back to the newest close"
  );
  assert_eq!(after.owned_event_clones - before.owned_event_clones, 0);
}

#[tokio::test]
async fn completion_blockers_check_stop_during_tree_index_build() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let root =
    test_fixtures::manager_session(features, "stop-root", "fable", None, "claude-parent").await;
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "stop-child".to_string(),
        task_parent_id: Some(root.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic child".to_string()),
        backend: Some("fable".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  features
    .store
    .create_task(
      CreateTask {
        request_id: "stop-leaf".to_string(),
        task_parent_id: Some(child.id),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "Synthetic leaf".to_string(), ..TaskSpec::default() }),
        name: Some("Synthetic leaf".to_string()),
        backend: Some("fable".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  features.store.invalidate_tree_index();
  let builds_before = features.store.task_tree_index_build_count();
  let completion = TaskCompletion::new(std::sync::Arc::clone(features));
  let mut checks = 0;

  let blockers = completion
    .completion_blockers_until(&root.id, &HashSet::new(), &HashSet::new(), &mut || {
      checks += 1;
      checks == 5
    })
    .unwrap();

  assert!(blockers.is_none(), "a stopped blocker scan returns no partial blocker list");
  assert_eq!(checks, 5, "completion checks the stop during task-index directory scanning");
  assert_eq!(
    features.store.task_tree_index_build_count(),
    builds_before,
    "the partial task index is discarded"
  );
}

/// A live manager turn of `session_id`: a registered run record with the test process as its launched child.
async fn live_manager_turn(
  features: &charliebot_services::hooks::FeatureContext,
  session_id: &str,
  run_id: &str,
) -> RunRecord {
  let guard = features.store.control_lock().await;
  let run = test_fixtures::run_record(session_id, run_id, RunKind::ManagerTurn);
  features.store.register_run_locked(&guard, session_id, run, None).await.unwrap();
  drop(guard);
  let pid = std::process::id();
  let pid_start = charliebot_core::proc_identity::read_pid_stat(pid).unwrap().pid_start;
  features.store.record_launch(session_id, run_id, pid, &pid_start).await.unwrap();
  features.store.read_run_sync(session_id, run_id).unwrap().unwrap()
}

async fn append_pending_input(
  features: &charliebot_services::hooks::FeatureContext,
  session_id: &str,
  input_id: &str,
) {
  features
    .store
    .append_chat_event(
      session_id,
      json!({"id": input_id, "type": "user", "content": "synthetic mid-turn input"}),
    )
    .await
    .unwrap();
}

/// The persisted `input_delivered` event that mid-turn delivery records for one input the live Run took.
async fn write_delivered_echo(
  features: &charliebot_services::hooks::FeatureContext,
  session_id: &str,
  run_id: &str,
  input_id: &str,
) {
  features
    .store
    .append_chat_event(
      session_id,
      json!({
        "type": charliebot_core::event_types::INPUT_DELIVERED,
        (charliebot_core::event_types::INPUT_EVENT_ID): input_id,
        "run_id": run_id,
      }),
    )
    .await
    .unwrap();
}

fn self_archive_evidence(run_id: &str) -> super::CompletionEvidence {
  super::CompletionEvidence {
    summary: "synthetic self-archive".to_string(),
    result_refs: vec![format!("{}{run_id}", super::RUN_REF_PREFIX)],
    run_ids: vec![run_id.to_string()],
    review_run_ids: Vec::new(),
    landing: None,
    user_finished: false,
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn self_archive_excludes_the_midturn_input_the_live_run_delivered() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let meta = test_fixtures::manager_session(
    features,
    "self-archive-live",
    "fable",
    None,
    "claude-self-archive",
  )
  .await;
  let run = live_manager_turn(features, &meta.id, "self-archive-run").await;
  append_pending_input(features, &meta.id, "in-midturn").await;
  write_delivered_echo(features, &meta.id, &run.id, "in-midturn").await;

  let completion = Arc::clone(&tasks.completion);
  let (status, answer) = completion
    .archive_own_task(&meta.id, "self-archive-1", &self_archive_evidence(&run.id), &run.id)
    .await
    .unwrap();
  assert_eq!(status, 202, "the delivered mid-turn input does not block the self-archive");
  assert_eq!(answer["status"], json!("pending_run_finish"));
  assert_eq!(features.store.task_state(&meta.id).unwrap(), "open");

  // The run ends with exit 0 and claims the input it echoed; the saved close then completes.
  let guard = features.store.control_lock().await;
  features
    .store
    .claim_input_events_locked(&guard, &meta.id, &run.id, &["in-midturn".to_string()])
    .unwrap();
  let mut outcome = charliebot_store::run_records::RunOutcome::new(
    charliebot_store::run_records::RunOutcomeKind::Success,
  );
  outcome.exit_code = Some(0);
  features.store.record_finish_locked(guard, &meta.id, &run.id, outcome).await.unwrap();
  completion.recheck_close_requests(&meta.id, &run.id).await.unwrap();
  assert_eq!(features.store.task_state(&meta.id).unwrap(), "archived");
}

#[tokio::test]
#[ignore = "integration"]
async fn self_archive_waits_when_the_run_ends_without_claiming_its_midturn_input() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let meta = test_fixtures::manager_session(
    features,
    "self-archive-failed",
    "fable",
    None,
    "claude-self-archive",
  )
  .await;
  let run = live_manager_turn(features, &meta.id, "self-archive-run").await;
  append_pending_input(features, &meta.id, "in-midturn").await;
  write_delivered_echo(features, &meta.id, &run.id, "in-midturn").await;

  let completion = Arc::clone(&tasks.completion);
  let (status, _) = completion
    .archive_own_task(&meta.id, "self-archive-1", &self_archive_evidence(&run.id), &run.id)
    .await
    .unwrap();
  assert_eq!(status, 202);

  // The run ends non-zero and never claims the delivered input: it stays pending and the task stays open.
  let guard = features.store.control_lock().await;
  let mut outcome = charliebot_store::run_records::RunOutcome::new(
    charliebot_store::run_records::RunOutcomeKind::Failed,
  );
  outcome.exit_code = Some(1);
  features.store.record_finish_locked(guard, &meta.id, &run.id, outcome).await.unwrap();
  completion.recheck_close_requests(&meta.id, &run.id).await.unwrap();
  assert_eq!(features.store.task_state(&meta.id).unwrap(), "open");
  let pending = tasks
    .dispatch
    .pending_inputs(&meta.id)
    .unwrap()
    .iter()
    .filter_map(|event| {
      event.get("id").and_then(charliebot_store::CompactValue::as_str).map(str::to_string)
    })
    .collect::<Vec<_>>();
  assert_eq!(pending, ["in-midturn"], "the unclaimed input stays pending for the next turn");
}

#[tokio::test]
#[ignore = "integration"]
async fn self_archive_still_blocks_on_an_input_queued_for_the_next_turn() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let meta = test_fixtures::manager_session(
    features,
    "self-archive-queued",
    "fable",
    None,
    "claude-self-archive",
  )
  .await;
  let run = live_manager_turn(features, &meta.id, "self-archive-run").await;
  append_pending_input(features, &meta.id, "in-midturn").await;
  append_pending_input(features, &meta.id, "in-queued").await;
  write_delivered_echo(features, &meta.id, &run.id, "in-midturn").await;

  let completion = Arc::clone(&tasks.completion);
  let error = completion
    .archive_own_task(&meta.id, "self-archive-1", &self_archive_evidence(&run.id), &run.id)
    .await
    .unwrap_err();
  match error {
    charliebot_store::StoreError::Conflict(blockers) => {
      let joined = blockers.join("\n");
      assert!(joined.contains("has unprocessed input: in-queued"), "{joined}");
      assert!(
        !joined.contains("in-midturn"),
        "the delivered input is not named as unprocessed: {joined}"
      );
    }
    error => panic!("expected a close conflict, got {error:?}"),
  }
}

#[tokio::test]
async fn an_agent_archive_holds_a_waiting_message_and_the_users_does_not() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let completion = Arc::clone(&tasks.completion);
  let agent = ArchiveAuthority::Agent { caller_task_id: "caller".to_string() };
  let quiet =
    test_fixtures::manager_session(features, "archive-quiet", "fable", None, "claude-quiet").await;
  completion
    .archive_subtree(&quiet.id, Some("archive-quiet"), "archived", &[], &[], &agent)
    .await
    .expect("nothing waits");

  let waiting =
    test_fixtures::manager_session(features, "archive-waiting", "fable", None, "claude-waiting")
      .await;
  append_pending_input(features, &waiting.id, "in-waiting").await;
  let error = completion
    .archive_subtree(&waiting.id, Some("archive-agent"), "archived", &[], &[], &agent)
    .await
    .unwrap_err();
  assert!(error.blockers().unwrap().join("\n").contains("in-waiting"), "{error:?}");
  completion
    .archive_subtree(
      &waiting.id,
      Some("archive-user"),
      "archived",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .expect("the user's archive stays immediate");
}

#[tokio::test]
#[ignore = "integration"]
async fn an_agent_archive_holds_a_covered_open_plan_until_it_settles() {
  let home = tempfile::tempdir().unwrap();
  let tasks = crate::test_support::task_runtime_over(test_fixtures::claude_features(
    &home.path().join("home"),
    &test_fixtures::claude_config(None),
  ));
  let features = &tasks.features;
  let completion = Arc::clone(&tasks.completion);
  let agent = ArchiveAuthority::Agent { caller_task_id: "caller".to_string() };
  // A session whose plan 1 is approved after the coverage constant, with `closed` as its close mark.
  let session = async |name: &str, closed: Value| {
    let id = test_fixtures::manager_session(features, name, "fable", None, name).await.id;
    let plan = json!({"id": 1, "title": "Replace the valves",
      "takeoff": {"v": 1, "at": "2026-12-26T00:00:00Z"}, "closed": closed});
    let registry = features.store.session_dir(&id).join("plans.json");
    fs::write(registry, json!({"plans": [plan]}).to_string()).expect("the plan registry writes");
    id
  };
  let archive = async |id: &str, authority: &ArchiveAuthority| {
    let request = format!("archive-{authority:?}");
    completion.archive_subtree(id, Some(&request), "archived", &[], &[], authority).await
  };
  let assert_held = |error: StoreError, id: &str| {
    let blockers = error.blockers().expect("a close conflict").join("\n");
    let plan = format!("{id}: open approved plan 1 \"Replace the valves\"; settle it with");
    assert!(blockers.contains(&plan), "{blockers}");
    assert!(blockers.contains("--as completed --report"), "{blockers}");
  };

  let open = session("archive-plan-open", Value::Null).await;
  assert_held(archive(&open, &agent).await.unwrap_err(), &open);
  let archived = archive(&open, &ArchiveAuthority::Operator).await;
  assert_eq!(archived.expect("the operator archive passes"), [open]);

  let settled = session("archive-plan-settled", json!({"as": "superseded"})).await;
  let archived = archive(&settled, &agent).await;
  assert_eq!(archived.expect("a settled plan holds nothing"), [settled]);

  let own = session("archive-plan-own", Value::Null).await;
  let run = live_manager_turn(features, &own, "own-archive-run").await;
  let evidence = self_archive_evidence(&run.id);
  let refused = completion.archive_own_task(&own, "own-archive", &evidence, &run.id).await;
  assert_held(refused.unwrap_err(), &own);
}

#[tokio::test]
#[ignore = "integration"]
async fn what_lands_while_a_restore_or_a_retry_waits_for_the_lock_decides_it() {
  let home = tempfile::tempdir().unwrap();
  let features =
    test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
  let tasks = crate::test_support::task_runtime_over(Arc::clone(&features));
  let completion = Arc::clone(&tasks.completion);
  let store = Arc::clone(&features.store);
  let meta =
    test_fixtures::manager_session(&features, "waits", "fable", None, "claude-waits").await;
  add_runs(&features, &meta, 1).await;
  let run_id = format!("{}-synthetic-run-000", meta.id);
  let archive = |guard| {
    let (store, id) = (Arc::clone(&store), meta.id.clone());
    async move {
      let event = charliebot_store::control_events::archived_close_event(
        &id,
        "synthetic-archive",
        "archived by the user",
        None,
        None,
        None,
        charliebot_store::control_events::ACTOR_USER,
        &[],
        &[],
      );
      store.append_control_fact(guard, &id, event).await.unwrap();
      store.invalidate_tree_index();
    }
  };

  // A retry that waits while the task is archived is refused.
  let guard = store.control_lock().await;
  let retry = tokio::spawn({
    let (features, id, run_id) = (Arc::clone(&features), meta.id.clone(), run_id.clone());
    async move {
      let cfg = features.config.get().unwrap();
      let store = &features.store;
      crate::task_sessions::create_retry(store, &cfg, &id, "retry-1", &run_id, None, None).await
    }
  });
  tokio::time::sleep(std::time::Duration::from_millis(300)).await;
  archive(&guard).await;
  guard.release().await.unwrap();
  let refused = retry.await.unwrap();
  assert!(matches!(refused, Err(StoreError::Conflict(_))), "{refused:?}");

  // A restore that waits while another request reopens the task reopens nothing.
  let guard = store.control_lock().await;
  let restore = tokio::spawn({
    let (completion, id) = (Arc::clone(&completion), meta.id.clone());
    async move { completion.restore_chain(&id, "restore-second", "second").await }
  });
  tokio::time::sleep(std::time::Duration::from_millis(300)).await;
  completion
    .restore_chain_locked(&guard, &meta.id, "restore-first", "user", "first")
    .await
    .unwrap();
  guard.release().await.unwrap();
  assert_eq!(restore.await.unwrap().unwrap(), Vec::<String>::new());
}

/// What reaches a parent's log between a holder's read outside the control lock and the lock itself.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
  Appended,
  AppendedAndLoaded,
  ReportDelivered,
}

/// A close and a send append to a session whose log can be long. Under the control lock they fold only the lines that
/// landed since their read outside it: they parse no checkpoint, which grows with the log, and fold nothing from the
/// log's start. A report that landed meanwhile is not appended again.
#[tokio::test]
async fn a_close_and_a_send_fold_only_the_appended_lines_under_the_control_lock() {
  use Meanwhile::{Appended, AppendedAndLoaded, ReportDelivered};
  for (close, meanwhile) in [
    (true, Appended),
    (true, AppendedAndLoaded),
    (true, ReportDelivered),
    (false, Appended),
    (false, AppendedAndLoaded),
  ] {
    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(
      &home.path().join("home"),
      &test_fixtures::claude_config(None),
    );
    let store = &features.store;
    let parent = test_fixtures::manager_session(&features, "long-parent", "fable", None, "c").await;
    let worker =
      test_fixtures::dispatched_worker_session(&features, &parent.id, "w", "w", "/tmp/x").await;
    store.clear_chat_events_cache(&parent.id);
    let (completion, dispatcher) =
      TaskCompletion::with_dispatcher(std::sync::Arc::clone(&features));
    let evidence = crate::completion_evidence::CompletionEvidence {
      summary: "done".to_string(),
      result_refs: vec!["none:synthetic".to_string()],
      ..Default::default()
    };
    let none = HashSet::new();
    // The close reads the parent, then takes the worker's receiving lock and the control lock. Another task holds the
    // lock that stops the work there.
    let (held, is_held) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let holder = tokio::spawn({
      let (store, worker_id) = (Arc::clone(store), worker.id.clone());
      async move {
        let lock = (charliebot_store::RECEIVING_SESSION, worker_id.as_str());
        let _place = if close { Some(store.place_locks([lock]).await) } else { None };
        let _control = if close { None } else { Some(store.control_lock().await) };
        held.send(()).unwrap();
        released.await.unwrap();
      }
    });
    is_held.await.unwrap();
    let mut work: BoxFuture<'_, ()> = if close {
      Box::pin(async {
        completion
          .close_now(&worker.id, "req", &evidence, "system", "cancelled", &none, &none)
          .await
          .unwrap();
      })
    } else {
      Box::pin(async {
        dispatcher
          .admit_input(&parent.id, "user", "hello", "user", json!({"request_id": "send"}))
          .await
          .unwrap();
      })
    };
    // Builds are held, so one poll runs up to the held lock.
    let mut work = std::pin::pin!(charliebot_store::hold_aggregator_builds(&mut work));
    assert!(futures_util::poll!(work.as_mut()).is_pending());
    let close_id = charliebot_store::control_events::stable_close_event_id(&worker.id, "req");
    let report_id =
      charliebot_store::control_events::stable_child_report_id(&worker.id, &close_id, &parent.id);
    let line = match meanwhile {
      ReportDelivered => json!({"id": report_id, "type": "child_report"}),
      _ => json!({"type": "assistant", "content": "meanwhile"}),
    };
    store.append_chat_event(&parent.id, line).await.unwrap();
    if matches!(meanwhile, AppendedAndLoaded) {
      store.load_chat_events_shared_sync(&parent.id).unwrap();
    }
    let before = store.history_work();
    release.send(()).unwrap();
    holder.await.unwrap();
    work.await;
    let after = store.history_work();
    assert_eq!(
      (after.checkpoint_parses, after.full_folds),
      (before.checkpoint_parses, before.full_folds),
      "close={close} {meanwhile:?}"
    );
    if close {
      let reports = store.load_chat_events_sync(&parent.id).unwrap();
      let reports =
        reports.iter().filter(|event| event.to_value()["id"] == report_id.as_str()).count();
      assert_eq!(reports, 1, "{meanwhile:?}");
    }
  }
}

/// A close whose hold waits on a facts cache past the limit says so in its `slow_control_lock` line, with the split of
/// the holder's thread.
#[tokio::test]
async fn a_slow_close_hold_logs_the_step_that_took_its_time_and_the_thread_split() {
  // Short, so the test stays inside the unit-test time limit.
  const LIMIT: Duration = Duration::from_millis(20);
  let events = RecordedEvents::default();
  let _capture = install_events(Arc::new(events.clone()));
  let home = tempfile::tempdir().unwrap();
  let features =
    test_fixtures::claude_features(&home.path().join("home"), &test_fixtures::claude_config(None));
  let store = &features.store;
  let parent = test_fixtures::manager_session(&features, "slow-parent", "fable", None, "c").await;
  let worker =
    test_fixtures::dispatched_worker_session(&features, &parent.id, "w", "w", "/tmp/x").await;
  let (completion, _dispatcher) = TaskCompletion::with_dispatcher(Arc::clone(&features));
  let evidence = crate::completion_evidence::CompletionEvidence {
    summary: "done".to_string(),
    result_refs: vec!["none:synthetic".to_string()],
    ..Default::default()
  };
  let none = HashSet::new();
  store.set_slow_control_lock_limit_for_test(LIMIT);
  let control = store.control_lock().await;
  let mut work = Box::pin(completion.close_now(
    &worker.id,
    "req",
    &evidence,
    "system",
    "cancelled",
    &none,
    &none,
  ));
  // Builds are held, so one poll runs up to the held control lock, past the reads that the close makes before it.
  let mut work = std::pin::pin!(charliebot_store::hold_aggregator_builds(&mut work));
  assert!(futures_util::poll!(work.as_mut()).is_pending());
  let (held, is_held) = std::sync::mpsc::channel();
  let (release, released) = std::sync::mpsc::channel::<()>();
  let holder = std::thread::spawn({
    let store = Arc::clone(store);
    move || {
      let _cache = store.hold_node_facts_cache_for_test();
      held.send(()).unwrap();
      released.recv().unwrap();
      std::thread::sleep(LIMIT * 2);
    }
  });
  is_held.recv().unwrap();
  control.release().await.unwrap();
  release.send(()).unwrap();
  work.await.unwrap();
  holder.join().unwrap();

  // A loaded host can push another hold past the short limit, so the step picks the line.
  let lines = events
    .events()
    .into_iter()
    .filter(|line| line.get("message").is_some_and(|name| name == "slow_control_lock"))
    .collect::<Vec<_>>();
  let waited = lines
    .iter()
    .filter(|line| line["hold_steps"].starts_with("\"facts_cache_mutex_wait="))
    .collect::<Vec<_>>();
  assert_eq!(waited.len(), 1, "{lines:?}");
  let line = waited[0];
  assert!(line["location"].contains("completion.rs"), "{line:?}");
  assert_eq!(line["hold_split"], "\"complete\"");
  for field in ["hold_cpu_ms", "hold_run_queue_ms", "hold_blocked_ms"] {
    assert!(line.contains_key(field), "{line:?}");
  }
}
