mod dispatch_support;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_services::RuntimeHooks;

/// A pool on a fresh home; these tests never record a member out, so the home needs no state file.
fn test_pool() -> Arc<BackendPool> {
  let home = tempfile::tempdir().unwrap();
  Arc::new(BackendPool::new(
    Arc::new(RuntimeHooks::new()),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  ))
}
use charliebot_agents::event_builders::make_master_done_event;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_store::metadata::{
  ColdReadSpec, SessionMetadata, SessionStatus, TaskApprover, TaskProfile, TaskSpec, TaskType,
  UtcDateTime,
};
use charliebot_store::run_records::{
  self, RunKind, RunOutcome, RunOutcomeKind, RunRecord, SequenceRef,
};
use charliebot_store::session_fork::ElonePlaces;
use charliebot_store::{
  ChatEvent, ControlGuard, CreateTask, StoreError, StoreHookFuture, StoreResult, TaskCaller,
};
use charliebot_tasks::completion::ArchiveAuthority;
use charliebot_tasks::completion::TaskCompletion;
use charliebot_tasks::dispatch::{
  DispatchExecutor, child_report_text, inputs_not_pending_conflict, note_run_liveness,
  unprocessed_input_blocker,
};
use charliebot_tasks::execution::TaskExecutionAdapter;
use charliebot_tasks::master_queue::{MasterQueue, PersistAndBroadcastFn};
use charliebot_tasks::master_trigger::{TriggerMasterRequest, trigger_master};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use dispatch_support::{Harness, claim, input_fields, new_run, register_run};

struct DecliningExecutor;

impl DispatchExecutor for DecliningExecutor {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async { Ok(None) })
  }
}

struct CountingDecliningExecutor(std::sync::atomic::AtomicUsize);

impl DispatchExecutor for CountingDecliningExecutor {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      Ok(None)
    })
  }
}

#[tokio::test]
async fn admission_replays_stable_ids_and_refuses_untrusted_provenance() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;

  let fields =
    input_fields(&[("input_id", json!("user-1")), ("timestamp", json!("2026-01-02T00:00:00Z"))]);
  let mut first = harness
    .dispatcher
    .admit_input(&root.id, event_types::USER, "hello", "user", fields.clone())
    .await
    .unwrap();
  first.remove(event_types::EVENT_INDEX);
  let replay = harness
    .dispatcher
    .admit_input(&root.id, event_types::USER, "changed", "user", fields)
    .await
    .unwrap();
  assert_eq!(first, replay);
  assert_eq!(
    harness
      .store
      .load_all_facts(&root.id)
      .unwrap()
      .iter()
      .filter(|event| event["type"] == event_types::USER)
      .count(),
    1
  );

  assert!(matches!(
    harness.dispatcher.admit_input(&root.id, event_types::USER, "bad", "agent", json!({})).await,
    Err(StoreError::Forbidden(message)) if message == "only verified operator input is a real user message"
  ));
  assert!(matches!(
    harness
      .dispatcher
      .admit_input(&root.id, event_types::SCHEDULED_TRIGGER, "bad", "agent", json!({}))
      .await,
    Err(StoreError::Forbidden(message)) if message == "only the server's own scheduler mints scheduled triggers"
  ));
  assert!(matches!(
    harness
      .dispatcher
      .admit_input(
        &root.id,
        event_types::AGENT_MESSAGE,
        "bad",
        "agent",
        json!({"input_mode":"voice"})
      )
      .await,
    Err(StoreError::Invalid(message)) if message == "input_mode applies to a user message, not to agent_message"
  ));
}

#[tokio::test]
async fn worker_agent_messages_require_parent_identity_and_open_chain() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = harness.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;

  let parent_fields = json!({"from_session":root.id,"from_session_name":"Root"});
  assert!(matches!(
    harness
      .dispatcher
      .admit_input(
        &worker.id,
        event_types::AGENT_MESSAGE,
        "wrong sender",
        "agent",
        json!({"from_session":"outsider"})
      )
      .await,
    Err(StoreError::Forbidden(message)) if message.contains("must come from its parent task")
  ));
  harness
    .dispatcher
    .admit_input(&worker.id, event_types::AGENT_MESSAGE, "work", "agent", parent_fields.clone())
    .await
    .unwrap();
  assert_eq!(harness.dispatcher.pending_inputs(&worker.id).unwrap().len(), 1);

  harness.close_task(&root.id, "root-close", None).await;
  assert!(matches!(
    harness
      .dispatcher
      .admit_input(&worker.id, event_types::AGENT_MESSAGE, "after close", "agent", parent_fields)
      .await,
    Err(StoreError::Forbidden(message)) if message.contains("Delegation blocked:")
  ));
}

/// A parent's agent message reaches verify, cold-read, and implement children without a user message, and a message
/// from another sender is refused for every worker type.
#[tokio::test]
async fn agent_message_to_worker_passes_without_user_message_and_requires_parent() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let parent_fields = json!({"from_session": root.id, "from_session_name": "Root"});
  for task_type in [TaskType::Verify, TaskType::ColdRead, TaskType::Implement] {
    let child = typed_child(&harness, &root.id, task_type).await;
    let event = harness
      .dispatcher
      .admit_input(
        &child.id,
        event_types::AGENT_MESSAGE,
        "a note from the parent",
        "agent",
        parent_fields.clone(),
      )
      .await
      .unwrap();
    assert_eq!(event["content"], "a note from the parent");
    assert!(matches!(
      harness
        .dispatcher
        .admit_input(&child.id, event_types::AGENT_MESSAGE, "x", "agent", json!({"from_session": "outsider"}))
        .await,
      Err(StoreError::Forbidden(message)) if message.contains("must come from its parent task")
    ));
  }
}

/// A cold-read worker refuses a user message with a reason that names its parent manager session and stores no
/// message; an implement worker accepts the same message.
#[tokio::test]
async fn user_message_to_a_cold_read_worker_is_refused_with_the_parent_reason() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let cold_read = typed_child(&harness, &root.id, TaskType::ColdRead).await;
  assert!(matches!(
    harness.dispatcher.admit_input(&cold_read.id, event_types::USER, "one more question", "user", json!({})).await,
    Err(StoreError::Forbidden(message))
      if message.contains("reads one page and answers fixed questions") && message.contains("parent manager session")
  ));
  assert!(
    harness
      .store
      .load_all_facts(&cold_read.id)
      .unwrap()
      .iter()
      .all(|event| event["type"] != event_types::USER)
  );
  let implement = typed_child(&harness, &root.id, TaskType::Implement).await;
  harness
    .dispatcher
    .admit_input(&implement.id, event_types::USER, "one more change", "user", json!({}))
    .await
    .unwrap();
}

/// A worker child of `parent` whose task record names `task_type`; a cold-read child names a page too.
async fn typed_child(harness: &Harness, parent: &str, task_type: TaskType) -> SessionMetadata {
  let cold_read = (task_type == TaskType::ColdRead).then(|| ColdReadSpec {
    page_path: "/synthetic/plan.html".to_string(),
    genre: "plan".to_string(),
    trigger: "t".to_string(),
  });
  let task = TaskSpec {
    goal: "check it".to_string(),
    repo_path: None,
    base_branch: None,
    task_type: Some(task_type),
    keep_worktree: false,
    cold_read,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  };
  harness
    .store
    .create_task(
      CreateTask {
        request_id: format!("child-{task_type:?}"),
        task_parent_id: Some(parent.to_string()),
        profile: TaskProfile::Worker,
        task: Some(task),
        name: Some("Child".to_string()),
        backend: None,
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn claims_are_durable_and_only_successful_owner_finish_acknowledges() {
  let harness = Harness::new();
  let task = harness.create_task("task", None, TaskProfile::Manager, "Task").await;
  let admitted = harness
    .dispatcher
    .admit_input(&task.id, event_types::USER, "batch", "user", json!({"input_id":"batch-1"}))
    .await
    .unwrap();
  let input_id = admitted["id"].as_str().unwrap().to_string();
  register_run(&harness, &task.id, "run-success").await;
  assert_eq!(
    claim(&harness, &task.id, "run-success").await.as_slice(),
    std::slice::from_ref(&input_id)
  );
  assert!(harness.dispatcher.pending_inputs(&task.id).unwrap().is_empty());
  harness
    .dispatcher
    .finish_run(&task.id, "run-success", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();
  assert_eq!(harness.completion.after_finish_count.load(std::sync::atomic::Ordering::Relaxed), 1);
  assert!(harness.store.facts_of(&task.id).unwrap().confirmed_input_ids.contains(&input_id));

  harness
    .dispatcher
    .admit_input(&task.id, event_types::USER, "failed batch", "user", json!({"input_id":"batch-2"}))
    .await
    .unwrap();
  register_run(&harness, &task.id, "run-failed").await;
  let failed_id = claim(&harness, &task.id, "run-failed").await[0].clone();
  harness
    .dispatcher
    .finish_run(&task.id, "run-failed", RunOutcome::new(RunOutcomeKind::Failed))
    .await
    .unwrap();
  assert_eq!(harness.completion.after_finish_count.load(std::sync::atomic::Ordering::Relaxed), 1);
  let facts = harness.store.facts_of(&task.id).unwrap();
  assert!(!facts.confirmed_input_ids.contains(&failed_id));
  assert!(
    !harness
      .dispatcher
      .pending_inputs(&task.id)
      .unwrap()
      .iter()
      .any(|event| event["id"] == failed_id)
  );
}

#[tokio::test]
async fn blocked_post_finish_completion_does_not_undo_the_durable_success() {
  let harness = Harness::new();
  let task = harness.create_task("task", None, TaskProfile::Manager, "Task").await;
  register_run(&harness, &task.id, "run-success").await;
  harness.completion.return_conflict.store(true, std::sync::atomic::Ordering::Relaxed);

  harness
    .dispatcher
    .finish_run(&task.id, "run-success", RunOutcome::new(RunOutcomeKind::Success))
    .await
    .unwrap();

  assert_eq!(
    run_records::terminal_outcome(&harness.store.load_all_facts(&task.id).unwrap(), "run-success")
      .unwrap(),
    Some(RunOutcomeKind::Success)
  );
  assert_eq!(harness.completion.after_finish_count.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn batchless_finish_cannot_acknowledge_another_runs_claim() {
  let harness = Harness::new();
  let task = harness.create_task("task", None, TaskProfile::Manager, "Task").await;
  harness
    .dispatcher
    .admit_input(&task.id, event_types::USER, "owned", "user", json!({"input_id":"owned-1"}))
    .await
    .unwrap();
  register_run(&harness, &task.id, "run-owner").await;
  assert_eq!(claim(&harness, &task.id, "run-owner").await, ["owned-1"]);
  register_run(&harness, &task.id, "run-foreign").await;
  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.input_event_ids.push("owned-1".to_string());
  let error = harness.dispatcher.finish_run(&task.id, "run-foreign", outcome).await.unwrap_err();
  assert!(
    matches!(error, StoreError::Conflict(ref blockers) if blockers == &[inputs_not_pending_conflict(&task.id, &["owned-1".to_string()])])
  );
  assert!(
    run_records::terminal_outcome(&harness.store.load_all_facts(&task.id).unwrap(), "run-foreign")
      .unwrap()
      .is_none()
  );
}

#[tokio::test]
async fn stopped_queued_run_releases_its_claim_and_is_not_launched() {
  let harness = Harness::new();
  let task = harness.create_task("task", None, TaskProfile::Manager, "Task").await;
  harness
    .dispatcher
    .admit_input(&task.id, event_types::USER, "retry me", "user", json!({"input_id":"retry-1"}))
    .await
    .unwrap();
  register_run(&harness, &task.id, "run-stopped").await;
  assert_eq!(claim(&harness, &task.id, "run-stopped").await, ["retry-1"]);
  harness.stop_run(&task.id, "run-stopped", "stop-request-1").await;
  let claim_error = {
    let guard = harness.store.control_lock().await;
    harness.dispatcher.claim_input_batch_locked(&guard, &task.id, "run-stopped", None).unwrap_err()
  };
  assert!(matches!(
    claim_error,
    StoreError::Conflict(ref blockers)
      if blockers == &["run run-stopped has a durable stop request; it never launches"]
  ));
  harness.install_executor(vec![RunOutcomeKind::Success]);

  let decision = harness.dispatcher.dispatch_pending(&task.id).await.unwrap();
  assert_eq!(decision["launch"], true);
  assert_eq!(decision["run_id"], "run-1");
  assert!(
    run_records::terminal_outcome(&harness.store.load_all_facts(&task.id).unwrap(), "run-stopped")
      .unwrap()
      .is_none()
  );
  assert!(harness.store.facts_of(&task.id).unwrap().confirmed_input_ids.contains("retry-1"));
}

#[tokio::test]
async fn dispatcher_never_launches_a_queued_sequence_run() {
  let harness = Harness::new();
  let manager = harness.create_task("root", None, TaskProfile::Manager, "PM").await;
  let leaf = harness.create_task("leaf", Some(&manager.id), TaskProfile::Worker, "leaf").await;
  // The owning package is gone: no registered controller claims this kind.
  let run = RunRecord {
    kind: RunKind::Iteration,
    sequence_ref: Some(SequenceRef {
      kind: "deleted_feature".to_string(),
      owner_ref: "deleted:loop-1".to_string(),
      position: 1,
    }),
    ..new_run(&leaf.id, "seq-run")
  };
  {
    let guard = harness.store.control_lock().await;
    harness
      .store
      .register_run_locked(&guard, &leaf.id, run, None)
      .await
      .expect("queued run registers");
  }
  // The executor has no scripted outcome, so a launch would fail the dispatch instead of passing silently.
  harness.install_executor(Vec::new());

  let decision = harness.dispatcher.dispatch_pending(&leaf.id).await.unwrap();

  assert_eq!(decision["launch"], false);
  let stored = harness
    .store
    .read_run_sync(&leaf.id, "seq-run")
    .unwrap()
    .expect("the queued run stays registered");
  assert_eq!(stored.pid, None, "nothing started");
  let events = harness.store.load_all_facts(&leaf.id).unwrap();
  assert!(run_records::terminal_outcome(&events, "seq-run").unwrap().is_none(), "nothing landed");
}

#[tokio::test]
async fn reports_are_stable_recovered_and_wake_the_parent_dispatcher() {
  let harness = Harness::new();
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = harness.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  harness.close_task(&child.id, "close-child", Some(&parent.id)).await;
  assert_eq!(harness.dispatcher.undelivered_report_blockers(&child.id).unwrap().len(), 1);
  let wake_count = Arc::new(CountingDecliningExecutor(std::sync::atomic::AtomicUsize::new(0)));
  harness.dispatcher.set_executor(Some(wake_count.clone()));
  let reports = harness.dispatcher.recover_pending_reports(&child.id).await.unwrap();
  assert_eq!(reports.len(), 1);
  assert_eq!(reports[0]["child_session_id"], child.id);
  assert_eq!(wake_count.0.load(std::sync::atomic::Ordering::Relaxed), 1);
  assert!(harness.dispatcher.undelivered_report_blockers(&child.id).unwrap().is_empty());
  assert!(
    harness
      .dispatcher
      .pending_inputs(&parent.id)
      .unwrap()
      .iter()
      .any(|event| event["type"] == event_types::CHILD_REPORT)
  );
  assert!(harness.dispatcher.recover_pending_reports(&child.id).await.unwrap().is_empty());
  assert_eq!(wake_count.0.load(std::sync::atomic::Ordering::Relaxed), 1);
  assert_eq!(harness.output_for(&[("parent", &parent.id)]).as_array().unwrap().len(), 1);

  let report = &reports[0];
  assert_eq!(
    child_report_text(&report.to_value(), Some("clone of source")),
    format!(
      "[Report from task {} (clone of source) | outcome completed] synthetic close",
      child.id
    )
  );
  assert_eq!(
    unprocessed_input_blocker(std::slice::from_ref(report)),
    format!("has unprocessed input: {}", report["id"].as_str().unwrap())
  );
}

/// A source that listens to no chat place.
struct NoPlaces;

impl ElonePlaces for NoPlaces {
  fn waiting_place_inputs(&self, _source_id: &str) -> StoreResult<HashSet<String>> {
    Ok(HashSet::new())
  }

  fn move_places_locked<'a>(
    &'a self,
    _guard: &'a ControlGuard,
    _source_id: &'a str,
    _successor_id: &'a str,
  ) -> StoreHookFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

#[tokio::test]
async fn elone_redelivers_a_subtree_close_report_before_the_source_closes() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let source = harness.create_task("source", Some(&root.id), TaskProfile::Manager, "Feature").await;
  let child = harness.create_task("child", Some(&source.id), TaskProfile::Worker, "Child").await;
  // The crash window: the child's close fact is durable and its report is not delivered yet.
  harness.close_task(&child.id, "close-child", Some(&source.id)).await;
  assert_eq!(harness.dispatcher.undelivered_report_blockers(&child.id).unwrap().len(), 1);

  let completion = TaskCompletion::new(Arc::clone(&harness.features));
  completion.set_dispatcher(Arc::clone(&harness.dispatcher));
  harness
    .store
    .elone_session(&source.id, 0, None, &NoPlaces, &*harness.dispatcher, &completion)
    .await
    .unwrap();

  let facts = harness.store.load_all_facts(&source.id).unwrap();
  let reports: Vec<usize> = facts
    .iter()
    .enumerate()
    .filter(|(_, e)| e["type"] == event_types::CHILD_REPORT)
    .map(|(i, _)| i)
    .collect();
  let closes: Vec<usize> = facts
    .iter()
    .enumerate()
    .filter(|(_, e)| e["type"] == event_types::TASK_CLOSED)
    .map(|(i, _)| i)
    .collect();
  assert_eq!((reports.len(), closes.len()), (1, 1));
  assert!(reports[0] < closes[0]);
  assert_eq!(facts[reports[0]]["child_session_id"], child.id);
  assert_eq!(facts[closes[0]]["outcome"], "archived");
  assert!(harness.dispatcher.undelivered_report_blockers(&child.id).unwrap().is_empty());
}

#[tokio::test]
async fn acknowledging_one_child_report_leaves_the_later_report_pending_after_reload() {
  let harness = Harness::new();
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child_a =
    harness.create_task("child-a", Some(&parent.id), TaskProfile::Worker, "Child A").await;
  let child_b =
    harness.create_task("child-b", Some(&parent.id), TaskProfile::Worker, "Child B").await;
  harness.close_task(&child_a.id, "close-a", Some(&parent.id)).await;
  harness.dispatcher.recover_pending_reports(&child_a.id).await.unwrap();
  let first_report = harness.dispatcher.pending_inputs(&parent.id).unwrap()[0].clone();

  harness.install_executor(vec![RunOutcomeKind::Success]);
  let decision = harness.dispatcher.dispatch_pending(&parent.id).await.unwrap();
  assert_eq!(decision["launch"], true);
  let acknowledged = harness
    .store
    .load_all_facts(&parent.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::RUN_FINISHED && event["outcome"] == "success")
    .unwrap();
  assert_eq!(acknowledged["input_event_ids"].to_value(), json!([first_report["id"].to_value()]));

  harness.dispatcher.set_executor(None);
  harness.close_task(&child_b.id, "close-b", Some(&parent.id)).await;
  harness.dispatcher.recover_pending_reports(&child_b.id).await.unwrap();

  let reloaded = charliebot_tasks::dispatch::Dispatcher::new(
    Arc::clone(&harness.store),
    Arc::clone(&harness.features),
    harness.completion.clone(),
    harness.completion.clone(),
  );
  let pending = reloaded.pending_inputs(&parent.id).unwrap();
  assert_eq!(pending.len(), 1);
  assert_eq!(pending[0]["child_session_id"], child_b.id);
}

#[tokio::test]
async fn child_report_provenance_and_source_fallback_follow_the_history_parent() {
  let harness = Harness::new();
  let source = harness.create_task("source", None, TaskProfile::Manager, "Source").await;
  let child =
    harness.create_task("history-child", None, TaskProfile::Manager, "History child").await;
  harness.set_history_parent(&child.id, &source.id).await;
  assert_eq!(
    harness.dispatcher.child_report_provenance(&child.id).await.unwrap(),
    Some(format!("clone of {}", source.id))
  );
  let created = harness.dispatcher.report_source_event(&child.id, "worker").unwrap();
  assert_eq!(created["type"], event_types::TASK_CREATED);
  let reports: Vec<ChatEvent> = vec![
    json!({"type":event_types::CHILD_REPORT,"child_session_id":child.id}).into(),
    json!({"type":event_types::CHILD_REPORT,"child_session_id":child.id}).into(),
  ];
  assert_eq!(harness.dispatcher.child_report_provenances(&reports).await.unwrap().len(), 1);

  let (report, created) = harness
    .dispatcher
    .deliver_child_report(&child.id, created, "completed", "", None, None)
    .await
    .unwrap();
  assert!(report.is_null());
  assert!(!created);

  harness.set_successor(&source.id, &child.id).await;
  assert_eq!(
    harness.dispatcher.child_report_provenance(&child.id).await.unwrap(),
    Some(format!("elone of {}", source.id))
  );
}

#[tokio::test]
async fn trigger_master_redirects_to_successor_and_pulls_back_archived_node() {
  let harness = Harness::new();
  let source = harness.create_task("source", None, TaskProfile::Manager, "Source").await;
  let successor = harness.create_task("successor", None, TaskProfile::Manager, "Successor").await;
  harness.set_successor(&source.id, &successor.id).await;
  trigger_master(
    &harness.features,
    &harness.dispatcher,
    TriggerMasterRequest::new(&source.id, "wake successor"),
  )
  .await
  .unwrap();
  let successor_inputs = harness.dispatcher.pending_inputs(&successor.id).unwrap();
  assert_eq!(successor_inputs.len(), 1);
  assert_eq!(successor_inputs[0]["from_session"], source.id);
  assert_eq!(successor_inputs[0]["from_session_name"], "Source");

  let archived = harness.create_task("archived", None, TaskProfile::Manager, "Archived").await;
  harness.archive_task(&archived.id).await;
  trigger_master(
    &harness.features,
    &harness.dispatcher,
    TriggerMasterRequest::new(&archived.id, "pull back"),
  )
  .await
  .unwrap();
  assert_eq!(harness.store.task_state(&archived.id).unwrap(), "open");
  assert_eq!(harness.dispatcher.pending_inputs(&archived.id).unwrap().len(), 1);
}

#[tokio::test]
async fn trigger_master_dispatches_an_existing_stable_input_once() {
  let harness = Harness::new();
  let task = harness.create_task("task", None, TaskProfile::Manager, "Task").await;
  harness
    .dispatcher
    .admit_input(
      &task.id,
      event_types::AGENT_MESSAGE,
      "summon prompt",
      "agent",
      json!({"input_id":"existing-wake","from_session":task.id,"from_session_name":"Synthetic"}),
    )
    .await
    .unwrap();
  harness.install_executor(vec![RunOutcomeKind::Success]);
  let mut request = TriggerMasterRequest::new(&task.id, "summon prompt");
  request.input_id = Some("existing-wake");
  request.from_session = Some(&task.id);
  request.from_session_name = Some("Synthetic");

  trigger_master(&harness.features, &harness.dispatcher, request).await.unwrap();

  let events = harness.store.load_all_facts(&task.id).unwrap();
  assert_eq!(events.iter().filter(|event| event["id"] == "existing-wake").count(), 1);
  let finished = events.iter().rfind(|event| event["type"] == event_types::RUN_FINISHED).unwrap();
  assert_eq!(finished["input_event_ids"].to_value(), json!(["existing-wake"]));
}

#[tokio::test]
async fn dispatch_without_executor_returns_reason_and_liveness_opens_run() {
  let harness = Harness::new();
  let worker = harness.create_task("worker", None, TaskProfile::Worker, "Worker").await;
  harness
    .dispatcher
    .admit_input(&worker.id, event_types::USER, "work", "user", json!({}))
    .await
    .unwrap();
  let decision = harness.dispatcher.dispatch_pending(&worker.id).await.unwrap();
  assert_eq!(decision["launch"], false);
  assert_eq!(decision["reason"], "execution adapters register in the next stage");
  let mut run = new_run(&worker.id, "run-live");
  run.started_at =
    Some(charliebot_store::metadata::UtcDateTime::parse("2026-01-02T00:00:00Z").unwrap());
  note_run_liveness(&harness.store, &worker.id, &run).await;
  assert_eq!(harness.store.busy_since(&worker.id), run.started_at);
}

#[tokio::test]
async fn dispatch_decisions_report_empty_queued_and_lost_reservation_reasons() {
  let harness = Harness::new();
  let task = harness.create_task("task", None, TaskProfile::Manager, "Task").await;
  let empty = harness.dispatcher.dispatch_pending(&task.id).await.unwrap();
  assert_eq!(empty["launch"], false);
  assert_eq!(empty["reason"], "no pending inputs");

  harness
    .dispatcher
    .admit_input(
      &task.id,
      event_types::USER,
      "queued work",
      "user",
      json!({"input_id":"queued-input"}),
    )
    .await
    .unwrap();
  register_run(&harness, &task.id, "run-queued").await;
  let pending_executor = harness.dispatcher.dispatch_pending(&task.id).await.unwrap();
  assert_eq!(pending_executor["reason"], "execution adapters register in the next stage");

  harness.dispatcher.set_executor(Some(Arc::new(DecliningExecutor)));
  let reservation_lost = harness.dispatcher.dispatch_pending(&task.id).await.unwrap();
  assert_eq!(reservation_lost["reason"], "queued run run-queued was not launched by this call");
}

#[tokio::test]
async fn machine_input_to_a_closed_node_is_archived_and_does_not_dispatch() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = harness.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  harness
    .dispatcher
    .admit_input(
      &worker.id,
      event_types::USER,
      "retain this",
      "user",
      json!({"input_id":"before-close"}),
    )
    .await
    .unwrap();
  harness.close_task(&worker.id, "close-worker", None).await;

  assert!(matches!(
    harness
      .dispatcher
      .admit_input(
        &worker.id,
        event_types::AGENT_MESSAGE,
        "late machine input",
        "agent",
        json!({"from_session":root.id})
      )
      .await,
    Err(StoreError::Archived(id)) if id == worker.id
  ));
  let decision = harness.dispatcher.dispatch_pending(&worker.id).await.unwrap();
  assert_eq!(decision["launch"], false);
  assert_eq!(decision["reason"], "task is closed; input retained as history");
  assert!(harness.dispatcher.pending_inputs(&worker.id).unwrap().is_empty());
}

/// A user message to a worker that finished is refused at admission: nothing is queued and the worker stays finished.
/// A user message to an open worker is admitted.
#[tokio::test]
async fn user_message_to_a_finished_worker_is_refused_at_admission() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let finished =
    harness.create_task("finished", Some(&root.id), TaskProfile::Worker, "Finished").await;
  let open = harness.create_task("open", Some(&root.id), TaskProfile::Worker, "Open").await;
  harness.close_task(&finished.id, "close-finished", None).await;

  let refused = harness
    .dispatcher
    .admit_input(
      &finished.id,
      event_types::USER,
      "after the finish",
      "user",
      json!({"input_id": "after-finish"}),
    )
    .await;
  assert!(matches!(
    refused,
    Err(StoreError::Forbidden(message)) if message.contains(&finished.id) && message.contains("parent manager session")
  ));
  assert_eq!(
    harness.store.task_state(&finished.id).unwrap(),
    "completed",
    "the refusal does not reopen the worker"
  );
  assert!(harness.dispatcher.pending_inputs(&finished.id).unwrap().is_empty());
  assert!(
    harness
      .store
      .load_all_facts(&finished.id)
      .unwrap()
      .iter()
      .all(|event| event["type"] != event_types::USER)
  );

  let admitted = harness
    .dispatcher
    .admit_input(&open.id, event_types::USER, "work", "user", json!({"input_id": "open-input"}))
    .await
    .unwrap();
  assert_eq!(admitted["id"], "open-input");
  assert_eq!(harness.dispatcher.pending_inputs(&open.id).unwrap().len(), 1);
}

/// A retry of a user message admitted before its worker finished returns the admitted event and reopens nothing.
#[tokio::test]
async fn retried_user_message_to_a_worker_that_then_finished_returns_its_event() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = harness.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  let admitted = harness
    .dispatcher
    .admit_input(
      &worker.id,
      event_types::USER,
      "work",
      "user",
      json!({"request_id": "send-before-finish"}),
    )
    .await
    .unwrap();
  harness.close_task(&worker.id, "close-worker", None).await;
  let retried = harness
    .dispatcher
    .admit_input(
      &worker.id,
      event_types::USER,
      "work",
      "user",
      json!({"request_id": "send-before-finish"}),
    )
    .await
    .unwrap();
  assert_eq!(retried["id"], admitted["id"]);
  assert_eq!(harness.store.task_state(&worker.id).unwrap(), "completed");
}

/// A user message still reopens a finished manager, as it did before the worker refusal.
#[tokio::test]
async fn user_message_still_reopens_a_finished_manager() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  harness.close_task(&root.id, "close-root", None).await;
  harness
    .dispatcher
    .admit_input(&root.id, event_types::USER, "again", "user", json!({"input_id": "again"}))
    .await
    .unwrap();
  assert_eq!(harness.store.task_state(&root.id).unwrap(), "open");
}

#[tokio::test]
async fn user_message_reopens_a_manager_after_replayed_closes() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let close = charliebot_store::control_events::build_control_event(
    event_types::TASK_CLOSED,
    "user",
    &root.id,
    Some(&charliebot_store::control_events::stable_close_event_id(&root.id, "close-root")),
    None,
    [
      (event_types::REQUEST_ID.to_string(), json!("close-root")),
      ("outcome".to_string(), json!("archived")),
      ("summary".to_string(), json!("archived by the user")),
      ("result_refs".to_string(), json!([])),
      ("run_ids".to_string(), json!([])),
      ("report_to".to_string(), Value::Null),
    ],
  );
  let guard = harness.store.control_lock().await;
  harness.store.append_control_fact(&guard, &root.id, close).await.unwrap();
  drop(guard);
  let close = harness
    .store
    .load_all_facts(&root.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::TASK_CLOSED)
    .expect("the manager has its first close fact");
  harness
    .dispatcher
    .reopen_chain_for_input(&root.id, "initial-restore", "sidebar unarchive")
    .await
    .unwrap();

  let close_line = serde_json::to_string(&close.to_value()).unwrap();
  let mut log = std::fs::OpenOptions::new()
    .append(true)
    .open(harness.store.chat_events_path(&root.id))
    .unwrap();
  for _ in 0..2 {
    std::io::Write::write_all(&mut log, format!("{close_line}\n").as_bytes()).unwrap();
  }
  drop(log);
  harness.store.clear_chat_events_cache(&root.id);
  assert_eq!(harness.store.task_state(&root.id).unwrap(), "archived");
  assert_eq!(harness.store.task_state_fast(&root.id).unwrap(), "archived");

  harness.install_executor(vec![RunOutcomeKind::Success]);
  harness
    .dispatcher
    .admit_input(
      &root.id,
      event_types::USER,
      "continue",
      "user",
      json!({"request_id":"user-after-replay"}),
    )
    .await
    .unwrap();
  let decision = harness.dispatcher.dispatch_pending(&root.id).await.unwrap();

  assert_eq!(decision["launch"], true, "the user input launches a manager run");
  assert_eq!(harness.store.task_state(&root.id).unwrap(), "open");
  assert_eq!(harness.store.task_state_fast(&root.id).unwrap(), "open");
  assert_eq!(
    harness
      .store
      .load_all_facts(&root.id)
      .unwrap()
      .iter()
      .filter(|event| event["type"] == event_types::TASK_REOPENED)
      .count(),
    2,
    "the user message records its reopen before launching"
  );
}

/// Records the run id each launch names; it reserves nothing.
#[derive(Default)]
struct RecordingLaunches(std::sync::Mutex<Vec<Option<String>>>);

impl DispatchExecutor for RecordingLaunches {
  fn launch<'a>(
    &'a self,
    _session_id: &'a str,
    _pending_inputs: &'a [ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      self
        .0
        .lock()
        .expect("recorded launches lock is not poisoned")
        .push(launch_run_id.map(str::to_string));
      Ok(None)
    })
  }
}

#[tokio::test]
async fn relay_under_a_closed_ancestor_queues_no_turn() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = harness.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  harness.close_task(&root.id, "close-root", None).await;
  let recorder = Arc::new(RecordingLaunches::default());
  harness.dispatcher.set_executor(Some(recorder.clone()));
  harness
    .dispatcher
    .admit_input(
      &worker.id,
      event_types::USER,
      "relay under the closed ancestor",
      "user",
      json!({"input_id":"relay-1"}),
    )
    .await
    .unwrap();

  let decision = harness.dispatcher.dispatch_pending(&worker.id).await.unwrap();

  assert_eq!(decision["launch"], false);
  assert_eq!(
    decision["reason"],
    format!("closed ancestor task(s): {}; input retained as history", root.id).as_str()
  );
  assert!(recorder.0.lock().expect("recorded launches lock is not poisoned").is_empty());
  assert!(harness.store.list_run_records_sync(&worker.id).unwrap().is_empty());
}

#[tokio::test]
async fn relay_under_a_closed_ancestor_hands_off_a_queued_run_to_settle() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = harness.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  register_run(&harness, &worker.id, "queued-before-close").await;
  harness.close_task(&root.id, "close-root", None).await;
  let recorder = Arc::new(RecordingLaunches::default());
  harness.dispatcher.set_executor(Some(recorder.clone()));
  harness
    .dispatcher
    .admit_input(
      &worker.id,
      event_types::USER,
      "relay under the closed ancestor",
      "user",
      json!({"input_id":"relay-1"}),
    )
    .await
    .unwrap();

  let decision = harness.dispatcher.dispatch_pending(&worker.id).await.unwrap();

  assert_eq!(decision["launch"], false);
  assert_eq!(
    decision["reason"],
    format!("closed ancestor task(s): {}; input retained as history", root.id).as_str()
  );
  let launches = recorder.0.lock().expect("recorded launches lock is not poisoned").clone();
  assert_eq!(
    launches,
    [Some("queued-before-close".to_string())],
    "the queued run goes to its launch path, and no new turn is launched"
  );
  let runs = harness.store.list_run_records_sync(&worker.id).unwrap();
  assert_eq!(runs.iter().map(|run| run.id.as_str()).collect::<Vec<_>>(), ["queued-before-close"]);
}

/// Stamp a run record with the home that launched it, as a session store copied from that home keeps it.
fn restamp_home(harness: &Harness, session_id: &str, run_id: &str, home: &str) {
  let mut run =
    harness.store.read_run_sync(session_id, run_id).unwrap().expect("the run record exists");
  run.charliebot_home = Some(home.to_string());
  std::fs::write(
    harness.store.run_metadata_path(session_id, run_id),
    run_records::run_record_text(&run),
  )
  .unwrap();
}

#[tokio::test]
async fn relay_under_a_closed_ancestor_leaves_a_queued_run_another_home_launched_untouched() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let worker = harness.create_task("worker", Some(&root.id), TaskProfile::Worker, "Worker").await;
  register_run(&harness, &worker.id, "queued-elsewhere").await;
  restamp_home(&harness, &worker.id, "queued-elsewhere", "/elsewhere/charliebot-home");
  harness.close_task(&root.id, "close-root", None).await;
  let recorder = Arc::new(RecordingLaunches::default());
  harness.dispatcher.set_executor(Some(recorder.clone()));
  harness
    .dispatcher
    .admit_input(
      &worker.id,
      event_types::USER,
      "relay under the closed ancestor",
      "user",
      json!({"input_id":"relay-1"}),
    )
    .await
    .unwrap();

  let decision = harness.dispatcher.dispatch_pending(&worker.id).await.unwrap();

  assert_eq!(decision["launch"], false);
  assert!(
    recorder.0.lock().expect("recorded launches lock is not poisoned").is_empty(),
    "the run another home launched is not handed to the launch path"
  );
  let facts = harness.store.node_state(&worker.id).unwrap();
  assert!(
    !facts.runs.stop_requested("queued-elsewhere", None),
    "no stop request lands on the foreign run"
  );
  assert_eq!(facts.runs.terminal_outcome("queued-elsewhere").unwrap(), None);
}

/// Parse one synthetic timestamp.
fn ts(value: &str) -> UtcDateTime {
  UtcDateTime::parse(value).expect("synthetic timestamp parses")
}

/// The one node's current sidebar sort key.
async fn updated_at_of(harness: &Harness, session_id: &str) -> UtcDateTime {
  harness.store.get_session(session_id).await.unwrap().expect("session exists").updated_at
}

/// A user message moves no task-tree index field, and its lift is a metadata write the index reads in place. So admitting
/// one leaves the cached index in place: the next read builds nothing.
#[tokio::test]
async fn user_admission_leaves_the_task_tree_index_in_place() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = harness.create_task("child", Some(&root.id), TaskProfile::Manager, "Child").await;
  harness.store.task_tree_snapshot().unwrap();
  let builds = harness.store.task_tree_index_build_count();

  harness
    .dispatcher
    .admit_input(&child.id, event_types::USER, "my turn", "user", json!({"input_id":"m-index"}))
    .await
    .unwrap();
  harness.store.task_tree_snapshot().unwrap();
  assert_eq!(
    harness.store.task_tree_index_build_count(),
    builds,
    "a user message builds no task-tree index"
  );
}

/// The listing's session ids, newest first.
fn listing_ids(rows: &[SessionMetadata]) -> Vec<String> {
  rows.iter().map(|row| row.id.clone()).collect()
}

/// A real user message lifts the node it was sent to, forward only; its ancestors keep their places. A message to
/// an archived node reopens the chain and lifts only the reopened target.
#[tokio::test]
async fn user_admission_lifts_only_the_target_node() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let middle = harness.create_task("mid", Some(&root.id), TaskProfile::Manager, "Mid").await;
  let child = harness.create_task("child", Some(&middle.id), TaskProfile::Manager, "Child").await;
  let root_at = updated_at_of(&harness, &root.id).await;
  let middle_at = updated_at_of(&harness, &middle.id).await;
  let first = ts("2030-01-01T01:00:00Z");
  let second = ts("2030-01-01T02:00:00Z");

  let admit =
    |event_type: &'static str, actor: &'static str, content: &'static str, fields: Value| {
      let dispatcher = Arc::clone(&harness.dispatcher);
      let session_id = child.id.clone();
      async move { dispatcher.admit_input(&session_id, event_type, content, actor, fields).await }
    };
  admit(
    event_types::USER,
    "user",
    "my turn",
    json!({"input_id":"m1","timestamp":first.to_isoformat_text()}),
  )
  .await
  .unwrap();
  assert_eq!(updated_at_of(&harness, &child.id).await, first);
  assert_eq!(updated_at_of(&harness, &middle.id).await, middle_at);
  assert_eq!(updated_at_of(&harness, &root.id).await, root_at);

  // A replayed input_id returns the original event and lifts nothing; a new message lifts the target again.
  admit(
    event_types::USER,
    "user",
    "my turn",
    json!({"input_id":"m1","timestamp":second.to_isoformat_text()}),
  )
  .await
  .unwrap();
  assert_eq!(updated_at_of(&harness, &child.id).await, first);
  admit(
    event_types::USER,
    "user",
    "again",
    json!({"input_id":"m2","timestamp":second.to_isoformat_text()}),
  )
  .await
  .unwrap();
  assert_eq!(updated_at_of(&harness, &child.id).await, second);
  assert_eq!(updated_at_of(&harness, &middle.id).await, middle_at);
  assert_eq!(updated_at_of(&harness, &root.id).await, root_at);

  // Agent relays, scheduled triggers and child reports are machine traffic: none of them lifts, however fresh.
  for (event_type, actor) in [
    (event_types::AGENT_MESSAGE, "agent"),
    (event_types::SCHEDULED_TRIGGER, "system"),
    (event_types::CHILD_REPORT, "system"),
  ] {
    admit(event_type, actor, "machine traffic", json!({"timestamp":"2030-01-01T03:00:00Z"}))
      .await
      .unwrap();
  }
  assert_eq!(updated_at_of(&harness, &child.id).await, second);
  assert_eq!(updated_at_of(&harness, &middle.id).await, middle_at);
  assert_eq!(updated_at_of(&harness, &root.id).await, root_at);

  // A message to the root lifts the root and nothing below it.
  harness
    .dispatcher
    .admit_input(
      &root.id,
      event_types::USER,
      "to the root",
      "user",
      json!({"timestamp":"2030-01-01T05:00:00Z"}),
    )
    .await
    .unwrap();
  assert_eq!(updated_at_of(&harness, &root.id).await, ts("2030-01-01T05:00:00Z"));
  assert_eq!(updated_at_of(&harness, &middle.id).await, middle_at);
  assert_eq!(updated_at_of(&harness, &child.id).await, second);

  // Archiving the middle node archives the leaf beneath it. A message to the leaf reopens the archived ancestor
  // and the leaf, and lifts only the leaf.
  let completion = TaskCompletion::new(Arc::clone(&harness.features));
  completion.set_dispatcher(Arc::clone(&harness.dispatcher));
  let archived = completion
    .archive_subtree(
      &middle.id,
      Some("archive-amid"),
      "archived",
      &[],
      &[],
      &ArchiveAuthority::Operator,
    )
    .await
    .unwrap();
  assert_eq!(archived, [middle.id.clone(), child.id.clone()]);
  assert_eq!(harness.store.task_state(&child.id).unwrap(), "archived");
  let archived_middle_at = updated_at_of(&harness, &middle.id).await;
  let archived_root_at = updated_at_of(&harness, &root.id).await;
  let later = ts("2031-01-01T03:00:00Z");
  harness
    .dispatcher
    .admit_input(
      &child.id,
      event_types::USER,
      "to the archived branch",
      "user",
      json!({"timestamp":later.to_isoformat_text()}),
    )
    .await
    .unwrap();
  assert_eq!(harness.store.task_state(&child.id).unwrap(), "open");
  assert_eq!(updated_at_of(&harness, &child.id).await, later);
  assert_eq!(updated_at_of(&harness, &middle.id).await, archived_middle_at);
  assert_eq!(updated_at_of(&harness, &root.id).await, archived_root_at);
}

/// The append broadcasts `task_tree_changed`, so the lift must be durable by the time that append runs. The harness's
/// anchor reconciler observes the metadata save itself: at that point the user event is still absent from the log.
#[tokio::test]
async fn a_user_message_lift_is_stored_before_its_tree_changed_broadcast() {
  let harness = Harness::new();
  let root = harness.create_task("root", None, TaskProfile::Manager, "Root").await;
  let child = harness.create_task("child", Some(&root.id), TaskProfile::Manager, "Child").await;
  let when = ts("2030-02-02T02:00:00Z");
  let store = Arc::clone(&harness.store);
  let observed: Arc<Mutex<Vec<(UtcDateTime, bool)>>> = Arc::new(Mutex::new(Vec::new()));
  let sink = Arc::clone(&observed);
  harness.hooks.set_session_save_observer(Some(Arc::new(move |meta: &SessionMetadata| {
    let appended = store
      .load_all_facts(&meta.id)
      .expect("the session's facts read")
      .iter()
      .any(|event| event["type"] == event_types::USER);
    sink.lock().expect("the observation lock is not poisoned").push((meta.updated_at, appended));
  })));

  harness
    .dispatcher
    .admit_input(
      &child.id,
      event_types::USER,
      "my turn",
      "user",
      json!({"timestamp":when.to_isoformat_text()}),
    )
    .await
    .unwrap();

  assert_eq!(
    *observed.lock().expect("the observation lock is not poisoned"),
    vec![(when, false)],
    "the lift must be stored before the message is appended, so the append's refetch reads it"
  );
}

/// A user message moves only the row it was sent to; the siblings and the root rows keep their relative order.
#[tokio::test]
async fn a_messaged_child_lists_ahead_of_its_siblings_and_roots_keep_their_order() {
  let harness = Harness::new();
  let r1 = harness.create_task("r1", None, TaskProfile::Manager, "R1").await;
  let r2 = harness.create_task("r2", None, TaskProfile::Manager, "R2").await;
  let c1 = harness.create_task("c1", Some(&r1.id), TaskProfile::Manager, "C1").await;
  let c2 = harness.create_task("c2", Some(&r1.id), TaskProfile::Manager, "C2").await;
  let c3 = harness.create_task("c3", Some(&r1.id), TaskProfile::Manager, "C3").await;
  // Pin each sort key, oldest first, so the order comes from the test's times.
  for (seconds, node) in [(1, &c1), (2, &c2), (3, &c3), (4, &r1), (5, &r2)] {
    harness
      .store
      .update_thinking_state(&node.id, ts(&format!("2032-05-01T00:00:0{seconds}Z")))
      .await
      .unwrap();
  }
  let listing = harness.store.list_sessions_readonly(SessionStatus::Active).unwrap();
  assert_eq!(
    listing_ids(&listing),
    [r2.id.clone(), r1.id.clone(), c3.id.clone(), c2.id.clone(), c1.id.clone()]
  );

  harness
    .dispatcher
    .admit_input(
      &c1.id,
      event_types::USER,
      "my turn",
      "user",
      json!({"timestamp":"2032-05-01T00:00:10Z"}),
    )
    .await
    .unwrap();
  let listing = harness.store.list_sessions_readonly(SessionStatus::Active).unwrap();
  assert_eq!(
    listing_ids(&listing),
    [c1.id.clone(), r2.id.clone(), r1.id.clone(), c3.id.clone(), c2.id.clone()]
  );
}

#[tokio::test]
async fn user_message_lifts_a_node_ahead_of_one_that_only_received_a_scheduled_trigger() {
  let harness = Harness::new();
  let messaged = harness.create_task("messaged", None, TaskProfile::Manager, "Messaged").await;
  let scheduled = harness.create_task("scheduled", None, TaskProfile::Manager, "Scheduled").await;
  let base = "2032-04-05T00:00:00Z";
  harness
    .store
    .update_thinking_state(
      &messaged.id,
      charliebot_store::metadata::UtcDateTime::parse("2032-04-04T22:00:00Z").unwrap(),
    )
    .await
    .unwrap();
  harness
    .store
    .update_thinking_state(
      &scheduled.id,
      charliebot_store::metadata::UtcDateTime::parse("2032-04-04T23:00:00Z").unwrap(),
    )
    .await
    .unwrap();

  harness
    .dispatcher
    .admit_input(
      &scheduled.id,
      event_types::SCHEDULED_TRIGGER,
      "nightly fire",
      "system",
      json!({"timestamp":base}),
    )
    .await
    .unwrap();
  harness
    .dispatcher
    .admit_input(
      &messaged.id,
      event_types::USER,
      "my turn",
      "user",
      json!({"timestamp":"2032-04-04T23:30:00Z"}),
    )
    .await
    .unwrap();

  let listing = harness
    .store
    .list_sessions_readonly(charliebot_store::metadata::SessionStatus::Active)
    .unwrap();
  assert_eq!(listing[0].id, messaged.id);
  assert_eq!(listing[1].id, scheduled.id);
}

#[tokio::test]
async fn a_finished_manager_turn_persists_its_observation_before_master_done_and_run_finished() {
  let harness = Harness::new();
  let task = harness.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  register_run(&harness, &task.id, "run-turn").await;
  let pool = test_pool();
  let usage = Arc::new(charliebot_agents::usage::SessionUsage::new(
    Arc::clone(&harness.features.config),
    Arc::clone(&harness.features.store),
    Arc::clone(&harness.features.hooks),
  ));
  let queue = Arc::new(MasterQueue::new(Arc::clone(&pool), usage));
  let completion = Arc::new(TaskCompletion::new(Arc::clone(&harness.features)));
  completion.set_dispatcher(Arc::clone(&harness.dispatcher));
  let adapter = TaskExecutionAdapter::new(
    Arc::clone(&harness.features),
    pool,
    completion,
    queue,
    Arc::clone(&harness.dispatcher),
  );
  let option = BackendOption {
    id: "synthetic-backend".to_string(),
    label: "Synthetic backend".to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "synthetic".to_string(),
    type_fields: serde_yaml::Mapping::new(),
    visible: true,
  };
  // The run's raw log is set by the observation, so each master_done records whether it came after it.
  let raw_log_at_master_done = Arc::new(Mutex::new(Vec::new()));
  let persist_done: PersistAndBroadcastFn = {
    let store = Arc::clone(&harness.store);
    let raw_log_at_master_done = Arc::clone(&raw_log_at_master_done);
    Arc::new(move |session_id: String, event: Value| {
      let store = Arc::clone(&store);
      let raw_log_at_master_done = Arc::clone(&raw_log_at_master_done);
      Box::pin(async move {
        let run = store.read_run_sync(&session_id, "run-turn")?.expect("the run is registered");
        raw_log_at_master_done.lock().unwrap().push(run.raw_log_ref);
        store.persist_and_broadcast(&session_id, event).await?;
        Ok(())
      })
    })
  };
  let on_finish = adapter.manager_finish_recorder(
    &task,
    "run-turn",
    &option,
    PathBuf::from("raw-log.jsonl"),
    None,
    persist_done,
  );

  let handled = on_finish(
    Some("native-session".to_string()),
    0,
    Map::new(),
    make_master_done_event(0, false),
    None,
  )
  .await
  .unwrap();

  assert!(handled);
  assert_eq!(*raw_log_at_master_done.lock().unwrap(), [Some("raw-log.jsonl".to_string())]);
  let order = harness
    .store
    .load_all_facts(&task.id)
    .unwrap()
    .iter()
    .filter_map(|event| event["type"].as_str())
    .filter(|kind| *kind == "master_done" || *kind == "run_finished")
    .map(str::to_string)
    .collect::<Vec<_>>();
  assert_eq!(order, ["master_done", "run_finished"]);
  let run =
    harness.store.read_run_sync(&task.id, "run-turn").unwrap().expect("the run is registered");
  assert_eq!(run.raw_log_ref.as_deref(), Some("raw-log.jsonl"));
}

#[tokio::test]
#[ignore = "integration"]
async fn a_turn_end_that_lands_while_the_recorder_waits_is_not_written_twice() {
  let harness = Harness::new();
  let task = harness.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  register_run(&harness, &task.id, "run-turn").await;
  let pool = test_pool();
  let usage = Arc::new(charliebot_agents::usage::SessionUsage::new(
    Arc::clone(&harness.features.config),
    Arc::clone(&harness.features.store),
    Arc::clone(&harness.features.hooks),
  ));
  let queue = Arc::new(MasterQueue::new(Arc::clone(&pool), usage));
  let completion = Arc::new(TaskCompletion::new(Arc::clone(&harness.features)));
  completion.set_dispatcher(Arc::clone(&harness.dispatcher));
  let adapter = TaskExecutionAdapter::new(
    Arc::clone(&harness.features),
    pool,
    completion,
    queue,
    Arc::clone(&harness.dispatcher),
  );
  let option = BackendOption {
    id: "synthetic-backend".to_string(),
    label: "Synthetic backend".to_string(),
    model: "synthetic-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "synthetic".to_string(),
    type_fields: serde_yaml::Mapping::new(),
    visible: true,
  };
  // The run's raw log is set by the observation, so each master_done records whether it came after it.
  let raw_log_at_master_done = Arc::new(Mutex::new(Vec::new()));
  let persist_done: PersistAndBroadcastFn = {
    let store = Arc::clone(&harness.store);
    let raw_log_at_master_done = Arc::clone(&raw_log_at_master_done);
    Arc::new(move |session_id: String, event: Value| {
      let store = Arc::clone(&store);
      let raw_log_at_master_done = Arc::clone(&raw_log_at_master_done);
      Box::pin(async move {
        let run = store.read_run_sync(&session_id, "run-turn")?.expect("the run is registered");
        raw_log_at_master_done.lock().unwrap().push(run.raw_log_ref);
        store.persist_and_broadcast(&session_id, event).await?;
        Ok(())
      })
    })
  };
  let on_finish = adapter.manager_finish_recorder(
    &task,
    "run-turn",
    &option,
    PathBuf::from("raw-log.jsonl"),
    None,
    persist_done,
  );

  let guard = harness.store.control_lock().await;
  let finish = tokio::spawn(on_finish(
    Some("native-session".to_string()),
    0,
    Map::new(),
    make_master_done_event(0, false),
    None,
  ));
  tokio::time::sleep(std::time::Duration::from_millis(200)).await;
  assert!(!finish.is_finished(), "the recorder waits for the control lock");
  let mut recorded = make_master_done_event(0, false);
  recorded["run_id"] = json!("run-turn");
  harness.store.append_chat_event_locked(&guard, &task.id, recorded).unwrap();
  guard.release().await.unwrap();
  finish.await.unwrap().unwrap();

  assert!(raw_log_at_master_done.lock().unwrap().is_empty(), "no second turn end is written");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_changed_batch_waits_for_its_own_run_lock_before_registration() {
  let harness = Harness::new();
  let manager = harness.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  let sid = &manager.id;
  register_run(&harness, sid, "other").await;
  for id in ["first", "second"] {
    harness
      .dispatcher
      .admit_input(sid, event_types::USER, id, "user", json!({"input_id": id}))
      .await
      .unwrap();
  }
  let pool = test_pool();
  let usage = Arc::new(charliebot_agents::usage::SessionUsage::new(
    Arc::clone(&harness.features.config),
    Arc::clone(&harness.features.store),
    Arc::clone(&harness.features.hooks),
  ));
  let queue = Arc::new(MasterQueue::new(Arc::clone(&pool), usage));
  let completion = Arc::new(TaskCompletion::new(Arc::clone(&harness.features)));
  completion.set_dispatcher(Arc::clone(&harness.dispatcher));
  let adapter = TaskExecutionAdapter::new(
    Arc::clone(&harness.features),
    pool,
    completion,
    queue,
    Arc::clone(&harness.dispatcher),
  );
  let pending = harness.dispatcher.pending_inputs(sid).unwrap();
  let request = format!("dispatch:{}", charliebot_core::text_repr::sha256_hex("second"));
  let replacement = charliebot_store::control_events::stable_run_id(sid, &request);
  let replacement_lock = harness.store.run_lock(sid, &replacement).await;
  let other = harness.store.run_lock(sid, "other").await;
  let guard = harness.store.control_lock().await;
  let session = sid.clone();
  let mut start = tokio::spawn(async move { adapter.call(&session, &pending, None).await });
  tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  harness.store.claim_input_events_locked(&guard, sid, "other", &["first".into()]).unwrap();
  guard.release().await.unwrap();

  assert!(tokio::time::timeout(std::time::Duration::from_millis(200), &mut start).await.is_err());
  assert_eq!(harness.store.list_run_records_sync(sid).unwrap().len(), 1);
  let guard = harness.store.control_lock().await;
  harness.store.claim_input_events_locked(&guard, sid, "other", &["second".into()]).unwrap();
  guard.release().await.unwrap();
  drop(other);
  drop(replacement_lock);
  assert!(start.await.unwrap().unwrap().is_none());
  assert_eq!(harness.store.list_run_records_sync(sid).unwrap().len(), 1);
}

/// A registration puts its record in the kept listing, so the claim that follows it under the control lock reads no
/// record file.
#[tokio::test]
async fn a_claim_after_a_registration_reads_no_run_record() {
  let harness = Harness::new();
  let manager = harness.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  for index in 0..20 {
    register_run(&harness, &manager.id, &format!("run-{index}")).await;
  }
  harness
    .dispatcher
    .admit_input(&manager.id, event_types::USER, "Claimed", "user", json!({"input_id":"claimed"}))
    .await
    .unwrap();
  let _run_lists = harness.store.hold_session_run_lists(&manager.id);
  harness.dispatcher.pending_inputs(&manager.id).unwrap();

  let guard = harness.store.control_lock().await;
  harness
    .store
    .register_run_locked(
      &guard,
      &manager.id,
      RunRecord { kind: RunKind::ManagerTurn, ..dispatch_support::new_run(&manager.id, "run-new") },
      None,
    )
    .await
    .unwrap();
  let reads = harness.store.run_record_read_count();
  let claimed =
    harness.dispatcher.claim_input_batch_locked(&guard, &manager.id, "run-new", None).unwrap();

  assert_eq!(claimed, ["claimed"]);
  assert_eq!(harness.store.run_record_read_count() - reads, 0);
}

#[test]
fn input_blocker_truncates_after_eight_ids() {
  let values =
    (0..10).map(|index| json!({"id":format!("in-{index}")}).into()).collect::<Vec<ChatEvent>>();
  assert_eq!(
    unprocessed_input_blocker(&values),
    "has unprocessed input: in-0, in-1, in-2, in-3, in-4, in-5, in-6, in-7 (+2 more)"
  );
}

#[tokio::test]
async fn manager_finish_claims_only_echoed_pending_user_ids() {
  let harness = Harness::new();
  let manager = harness.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  let initial = harness
    .dispatcher
    .admit_input(&manager.id, event_types::USER, "Initial", "user", json!({"input_id":"initial"}))
    .await
    .unwrap();
  let run_id = "42400111-2222-3333-4444-555555555555";
  let guard = harness.store.control_lock().await;
  harness
    .store
    .register_run_locked(
      &guard,
      &manager.id,
      RunRecord { kind: RunKind::ManagerTurn, ..dispatch_support::new_run(&manager.id, run_id) },
      None,
    )
    .await
    .unwrap();
  let batch =
    harness.dispatcher.claim_input_batch_locked(&guard, &manager.id, run_id, None).unwrap();
  drop(guard);
  let initial_id = initial["id"].as_str().unwrap().to_string();
  assert_eq!(batch, [initial_id.as_str()]);
  harness.store.record_launch(&manager.id, run_id, 424_001, "1-424000").await.unwrap();

  let echoed = harness
    .dispatcher
    .admit_input(&manager.id, event_types::USER, "Echoed", "user", json!({"input_id":"echoed"}))
    .await
    .unwrap();
  let queued = harness
    .dispatcher
    .admit_input(
      &manager.id,
      event_types::USER,
      "Still pending",
      "user",
      json!({"input_id":"queued"}),
    )
    .await
    .unwrap();
  let agent = harness
    .dispatcher
    .admit_input(
      &manager.id,
      event_types::AGENT_MESSAGE,
      "Agent input",
      "agent",
      json!({"from_session":"agent-session"}),
    )
    .await
    .unwrap();
  let echoed_id = echoed["id"].as_str().unwrap().to_string();
  let queued_id = queued["id"].as_str().unwrap().to_string();
  let agent_id = agent["id"].as_str().unwrap().to_string();
  // The live Run delivered the echoed input; the runtime recorded that as a persisted `input_delivered` event.
  harness
    .store
    .append_chat_event(
      &manager.id,
      json!({"type": event_types::INPUT_DELIVERED, event_types::INPUT_EVENT_ID: echoed_id, "run_id": run_id}),
    )
    .await
    .unwrap();
  let facts = harness.store.load_all_facts(&manager.id).unwrap();
  let delivered = charliebot_tasks::midturn_delivery::delivered_input_ids(&facts, run_id);
  let claimed = charliebot_tasks::midturn_delivery::claim_finish_inputs(
    harness.dispatcher.as_ref(),
    &manager,
    run_id,
    RunKind::ManagerTurn,
    delivered,
    true,
  )
  .await
  .unwrap();

  assert_eq!(claimed, [echoed_id.as_str()]);
  let updated =
    harness.store.read_run_sync(&manager.id, run_id).unwrap().expect("the run is registered");
  assert_eq!(updated.input_event_ids, [initial_id.clone(), echoed_id.clone()]);
  let pending_ids = harness
    .dispatcher
    .pending_inputs(&manager.id)
    .unwrap()
    .iter()
    .map(|event| event["id"].as_str().unwrap().to_string())
    .collect::<std::collections::HashSet<_>>();
  assert_eq!(pending_ids, [queued_id.clone(), agent_id.clone()].into_iter().collect());

  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.exit_code = Some(0);
  harness.dispatcher.finish_run(&manager.id, run_id, outcome).await.unwrap();
  let finished = harness
    .store
    .load_all_facts(&manager.id)
    .unwrap()
    .into_iter()
    .find(|event| event["type"] == event_types::RUN_FINISHED && event["run_id"] == run_id)
    .expect("the run finished");
  assert_eq!(finished.to_value()["input_event_ids"], json!([initial_id, echoed_id]));
  let pending_ids = harness
    .dispatcher
    .pending_inputs(&manager.id)
    .unwrap()
    .iter()
    .map(|event| event["id"].as_str().unwrap().to_string())
    .collect::<std::collections::HashSet<_>>();
  assert_eq!(pending_ids, [queued_id, agent_id].into_iter().collect());
}

/// A worker's work run takes a message the user sends while it runs. The finish claims that message once, and the
/// worker starts no run for it afterwards.
#[tokio::test]
async fn worker_finish_claims_its_delivered_message_once_and_starts_no_run() {
  let harness = Harness::new();
  let worker = harness.create_task("worker", None, TaskProfile::Worker, "Worker").await;
  let initial = harness
    .dispatcher
    .admit_input(&worker.id, event_types::USER, "Initial", "user", json!({"input_id":"initial"}))
    .await
    .unwrap();
  let run_id = "42400222-2222-3333-4444-555555555555";
  let guard = harness.store.control_lock().await;
  harness
    .store
    .register_run_locked(
      &guard,
      &worker.id,
      RunRecord { kind: RunKind::Work, ..dispatch_support::new_run(&worker.id, run_id) },
      None,
    )
    .await
    .unwrap();
  let batch =
    harness.dispatcher.claim_input_batch_locked(&guard, &worker.id, run_id, None).unwrap();
  drop(guard);
  let initial_id = initial["id"].as_str().unwrap().to_string();
  assert_eq!(batch, [initial_id.as_str()]);
  harness.store.record_launch(&worker.id, run_id, 424_002, "1-424001").await.unwrap();

  let mid_run = harness
    .dispatcher
    .admit_input(&worker.id, event_types::USER, "Mid-run", "user", json!({"input_id":"mid-run"}))
    .await
    .unwrap();
  let mid_run_id = mid_run["id"].as_str().unwrap().to_string();
  // The live Run took the message into its work, and the runtime recorded that delivery.
  harness
    .store
    .append_chat_event(
      &worker.id,
      json!({"type": event_types::INPUT_DELIVERED, event_types::INPUT_EVENT_ID: mid_run_id, "run_id": run_id}),
    )
    .await
    .unwrap();
  let facts = harness.store.load_all_facts(&worker.id).unwrap();
  let delivered = charliebot_tasks::midturn_delivery::delivered_input_ids(&facts, run_id);
  let claimed = charliebot_tasks::midturn_delivery::claim_finish_inputs(
    harness.dispatcher.as_ref(),
    &worker,
    run_id,
    RunKind::Work,
    delivered,
    true,
  )
  .await
  .unwrap();
  assert_eq!(claimed, [mid_run_id.as_str()]);

  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.exit_code = Some(0);
  harness.dispatcher.finish_run(&worker.id, run_id, outcome).await.unwrap();
  let updated =
    harness.store.read_run_sync(&worker.id, run_id).unwrap().expect("the run is registered");
  assert_eq!(updated.input_event_ids, [initial_id, mid_run_id]);
  assert!(harness.dispatcher.pending_inputs(&worker.id).unwrap().is_empty());
  harness.dispatcher.dispatch_pending(&worker.id).await.unwrap();
  assert_eq!(
    harness.store.list_run_records_sync(&worker.id).unwrap().len(),
    1,
    "no run starts for the handled message"
  );
}

// The case covers the session kind and the later input's type; a thread session keeps queueing,
// and a web session with no live stream-json process queues the same way.
#[tokio::test]
async fn input_admitted_during_an_active_web_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("web", event_types::USER, "user").await;
}

#[tokio::test]
async fn agent_message_admitted_during_an_active_web_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("web", event_types::AGENT_MESSAGE, "agent").await;
}

#[tokio::test]
async fn input_admitted_during_an_active_slack_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("slack", event_types::USER, "user").await;
}

#[tokio::test]
async fn agent_message_admitted_during_an_active_slack_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("slack", event_types::AGENT_MESSAGE, "agent").await;
}

#[tokio::test]
async fn input_admitted_during_an_active_discord_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("discord", event_types::USER, "user").await;
}

#[tokio::test]
async fn agent_message_admitted_during_an_active_discord_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("discord", event_types::AGENT_MESSAGE, "agent").await;
}

#[tokio::test]
async fn input_admitted_during_an_active_feishu_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("feishu", event_types::USER, "user").await;
}

#[tokio::test]
async fn agent_message_admitted_during_an_active_feishu_run_waits_for_its_finish() {
  assert_input_admitted_after_active_run("feishu", event_types::AGENT_MESSAGE, "agent").await;
}

async fn assert_input_admitted_after_active_run(
  session_kind: &str,
  later_type: &str,
  later_actor: &str,
) {
  let harness = Harness::new();
  let manager = harness.create_task("manager", None, TaskProfile::Manager, "Manager").await;
  match session_kind {
    "feishu" => {
      harness
        .store
        .update_slot_fields(
          &manager.id,
          "feishu",
          Map::from_iter([(
            "feishu_origin".to_string(),
            json!({"tenant_key":"T","chat_id":"oc_1","root_id":"om_1"}),
          )]),
        )
        .await
        .unwrap();
    }
    "slack" => {
      harness
        .store
        .update_slot_fields(
          &manager.id,
          "slack",
          Map::from_iter([(
            "slack_origin".to_string(),
            json!({"team_id":"T","channel_id":"C","thread_ts":"1.0"}),
          )]),
        )
        .await
        .unwrap();
    }
    "discord" => {
      harness
        .store
        .update_slot_fields(
          &manager.id,
          "discord",
          Map::from_iter([(
            "discord_origin".to_string(),
            json!({"guild_id":"G","parent_channel_id":"C","thread_id":"1"}),
          )]),
        )
        .await
        .unwrap();
    }
    _ => {}
  }
  harness
    .store
    .append_chat_event(
      &manager.id,
      json!({"id":"first", "type":event_types::USER, "actor":"user", "content":"Take off. First."}),
    )
    .await
    .unwrap();
  let run1 = "42400211-2222-3333-4444-555555555555";
  {
    let guard = harness.store.control_lock().await;
    harness
      .store
      .register_run_locked(
        &guard,
        &manager.id,
        RunRecord { kind: RunKind::ManagerTurn, ..dispatch_support::new_run(&manager.id, run1) },
        None,
      )
      .await
      .unwrap();
    harness.dispatcher.claim_input_batch_locked(&guard, &manager.id, run1, None).unwrap();
    drop(guard);
  }
  harness.store.record_launch(&manager.id, run1, 424_002, "1-424002").await.unwrap();

  let admitted_later = harness
    .dispatcher
    .admit_input(
      &manager.id,
      later_type,
      "Second message.",
      later_actor,
      if later_type == event_types::AGENT_MESSAGE {
        json!({"from_session":"agent-session"})
      } else {
        json!({})
      },
    )
    .await
    .unwrap();
  let later_id = admitted_later["id"].as_str().unwrap().to_string();
  let decision_later = harness.dispatcher.dispatch_pending(&manager.id).await.unwrap();
  assert_eq!(
    decision_later["launch"],
    json!(false),
    "{session_kind} {later_type}: the active run consumes"
  );

  // The turn's own finish dispatches the waiting input: a scripted executor lands it as the next run.
  harness.install_executor(vec![RunOutcomeKind::Success]);
  let mut outcome = RunOutcome::new(RunOutcomeKind::Success);
  outcome.exit_code = Some(0);
  harness.dispatcher.finish_run(&manager.id, run1, outcome).await.unwrap();
  let decision_next = harness.dispatcher.dispatch_pending(&manager.id).await.unwrap();
  assert_eq!(
    decision_next["launch"],
    json!(true),
    "{session_kind} {later_type}: the next turn launches"
  );
  let run2 = decision_next["run_id"].as_str().unwrap().to_string();
  let second_run =
    harness.store.read_run_sync(&manager.id, &run2).unwrap().expect("the second run is registered");
  assert_eq!(second_run.input_event_ids, [later_id.as_str()], "{session_kind} {later_type}");
  assert!(
    harness.dispatcher.pending_inputs(&manager.id).unwrap().is_empty(),
    "{session_kind} {later_type}"
  );
}
