//! Child-report batching on a paused clock: a stored report waits out the hold while a sibling run
//! is live, then one turn claims every pending input. Each case drives `deliver_child_report` and
//! `dispatch_pending` on a synthetic task tree whose runs are records, not processes.

mod dispatch_support;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use charliebot_services::sequence::{
  QuotaFailure, SequenceBinding, SequenceController, SequenceTree,
};
use charliebot_store::metadata::{SCHEDULED_TASK, SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind, RunRecord, SequenceRef};
use dispatch_support::{Harness, ScriptedExecutor, new_run};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

/// A sequence controller that owns sessions carrying `scheduled_task`, standing in for the cron
/// controller's bound-session ownership.
struct ScheduledOwner;

impl SequenceController for ScheduledOwner {
  fn sequence_kind(&self) -> &'static str {
    "synthetic-scheduled"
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

  fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    None
  }

  fn owns_session(&self, meta: &SessionMetadata) -> bool {
    meta.extra.get(SCHEDULED_TASK).is_some_and(|value| !value.is_null())
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }
}

/// A run record that reads as live: a pid and no terminal fact.
async fn live_run(harness: &Harness, session_id: &str, run_id: &str) {
  let mut run = new_run(session_id, run_id);
  run.pid = Some(4242);
  run.pid_start = Some("synthetic-pid-start".to_string());
  run.started_at = Some(UtcDateTime::now());
  let guard = harness.store.control_lock().await;
  harness
    .store
    .register_run_locked(&guard, session_id, run, None)
    .await
    .expect("live run registers");
}

/// A queued sequence step on `session_id`, as a cron leaf or an improve iteration registers.
async fn sequence_run(harness: &Harness, session_id: &str, run_id: &str) {
  let run = RunRecord {
    kind: RunKind::Iteration,
    sequence_ref: Some(SequenceRef {
      kind: "improve".to_string(),
      owner_ref: "loops/1".to_string(),
      position: 0,
    }),
    ..new_run(session_id, run_id)
  };
  let guard = harness.store.control_lock().await;
  harness
    .store
    .register_run_locked(&guard, session_id, run, None)
    .await
    .expect("sequence run registers");
}

async fn finish_run(harness: &Harness, session_id: &str, run_id: &str) {
  harness
    .dispatcher
    .finish_run(session_id, run_id, RunOutcome::new(RunOutcomeKind::Success))
    .await
    .expect("run finishes");
}

/// Deliver a synthetic child report and return its event id.
async fn child_report(harness: &Harness, child_id: &str, parent_id: &str, tag: &str) -> String {
  let source = harness.dispatcher.report_source_event(child_id, "worker").expect("report source");
  let (report, created) = harness
    .dispatcher
    .deliver_child_report(child_id, source, "completed", tag, None, Some(parent_id))
    .await
    .expect("report delivers");
  assert!(created, "the report is new");
  report.to_value()["id"].as_str().expect("report id").to_string()
}

fn parent_runs(harness: &Harness, parent_id: &str) -> Vec<RunRecord> {
  harness.store.list_run_records_sync(parent_id).expect("parent run records")
}

fn parent_pending(harness: &Harness, parent_id: &str) -> usize {
  harness.dispatcher.pending_inputs(parent_id).expect("parent pending inputs").len()
}

/// Mark `session_id` as bound to a scheduled task, as a cron round's session carries.
async fn mark_scheduled(harness: &Harness, session_id: &str) {
  let mut meta = harness.store.get_session(session_id).await.unwrap().expect("session exists");
  meta.extra.insert(SCHEDULED_TASK.to_string(), json!("synthetic-task"));
  std::fs::write(
    harness.store.metadata_path(session_id),
    meta.to_json_string(&harness.registry.metadata_slots(), true),
  )
  .expect("scheduled metadata writes");
  harness.store.invalidate_cache(session_id);
  harness.store.invalidate_tree_index();
}

#[tokio::test(start_paused = true)]
async fn reports_inside_the_hold_claim_one_turn() {
  let harness = Harness::new();
  harness.install_executor(vec![RunOutcomeKind::Success; 4]);
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child_a = harness.create_task("child-a", Some(&parent.id), TaskProfile::Worker, "A").await;
  let child_b = harness.create_task("child-b", Some(&parent.id), TaskProfile::Worker, "B").await;
  let sibling =
    harness.create_task("sibling", Some(&parent.id), TaskProfile::Worker, "Sibling").await;
  live_run(&harness, &sibling.id, "sibling-run").await;

  let report_a = child_report(&harness, &child_a.id, &parent.id, "report a").await;
  tokio::time::sleep(Duration::from_secs(20)).await;
  let report_b = child_report(&harness, &child_b.id, &parent.id, "report b").await;

  assert!(parent_runs(&harness, &parent.id).is_empty(), "no turn before the deadline");
  assert_eq!(parent_pending(&harness, &parent.id), 2, "both reports stay pending");

  tokio::time::sleep(Duration::from_secs(99)).await;
  assert!(parent_runs(&harness, &parent.id).is_empty(), "the deadline has not passed");

  tokio::time::sleep(Duration::from_secs(2)).await;
  let runs = parent_runs(&harness, &parent.id);
  assert_eq!(runs.len(), 1, "the held reports claim one turn");
  assert!(runs[0].input_event_ids.contains(&report_a));
  assert!(runs[0].input_event_ids.contains(&report_b));
  assert_eq!(parent_pending(&harness, &parent.id), 0);
}

#[tokio::test(start_paused = true)]
async fn a_lone_report_waits_the_full_delay_while_a_sibling_runs() {
  let harness = Harness::new();
  harness.install_executor(vec![RunOutcomeKind::Success; 4]);
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = harness.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  let sibling =
    harness.create_task("sibling", Some(&parent.id), TaskProfile::Worker, "Sibling").await;
  live_run(&harness, &sibling.id, "sibling-run").await;

  let report = child_report(&harness, &child.id, &parent.id, "lone report").await;

  tokio::time::sleep(Duration::from_secs(119)).await;
  assert!(parent_runs(&harness, &parent.id).is_empty());
  // The sibling's run ends inside the hold without a new report: the deadline still dispatches.
  finish_run(&harness, &sibling.id, "sibling-run").await;

  tokio::time::sleep(Duration::from_secs(2)).await;
  let runs = parent_runs(&harness, &parent.id);
  assert_eq!(runs.len(), 1);
  assert!(runs[0].input_event_ids.contains(&report));

  tokio::time::sleep(Duration::from_secs(120)).await;
  assert_eq!(parent_runs(&harness, &parent.id).len(), 1, "no later turn starts");
}

#[tokio::test(start_paused = true)]
async fn the_last_running_childs_report_starts_the_turn_at_once() {
  let harness = Harness::new();
  harness.install_executor(vec![RunOutcomeKind::Success; 4]);
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let mut children = Vec::new();
  for name in ["a", "b", "c"] {
    children.push(
      harness
        .create_task(&format!("child-{name}"), Some(&parent.id), TaskProfile::Worker, name)
        .await,
    );
  }
  for (index, child) in children.iter().enumerate() {
    live_run(&harness, &child.id, &format!("run-{index}")).await;
  }

  let mut reports = Vec::new();
  for (index, child) in children.iter().enumerate() {
    finish_run(&harness, &child.id, &format!("run-{index}")).await;
    reports.push(child_report(&harness, &child.id, &parent.id, "child done").await);
    if index + 1 < children.len() {
      assert!(parent_runs(&harness, &parent.id).is_empty(), "a sibling still runs");
    }
  }

  let runs = parent_runs(&harness, &parent.id);
  assert_eq!(runs.len(), 1, "the last report dispatches without waiting");
  for report in &reports {
    assert!(runs[0].input_event_ids.contains(report));
  }
}

#[tokio::test(start_paused = true)]
async fn a_user_message_during_a_hold_dispatches_at_once_and_claims_the_report() {
  let harness = Harness::new();
  harness.install_executor(vec![RunOutcomeKind::Success; 4]);
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = harness.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  let sibling =
    harness.create_task("sibling", Some(&parent.id), TaskProfile::Worker, "Sibling").await;
  live_run(&harness, &sibling.id, "sibling-run").await;

  let report = child_report(&harness, &child.id, &parent.id, "held report").await;
  assert!(parent_runs(&harness, &parent.id).is_empty());

  let user = harness
    .dispatcher
    .admit_input(&parent.id, charliebot_core::event_types::USER, "hello", "user", json!({}))
    .await
    .expect("user input admits");
  let user_id = user.to_value()["id"].as_str().expect("user input id").to_string();
  harness.dispatcher.dispatch_pending(&parent.id).await.expect("user message dispatches");

  let runs = parent_runs(&harness, &parent.id);
  assert_eq!(runs.len(), 1, "the user message starts the turn at once");
  assert!(runs[0].input_event_ids.contains(&report), "the held report joins the turn");
  assert!(runs[0].input_event_ids.contains(&user_id));
}

#[tokio::test(start_paused = true)]
async fn a_restart_during_a_hold_delivers_the_report() {
  let harness = Harness::new();
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = harness.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  let sibling =
    harness.create_task("sibling", Some(&parent.id), TaskProfile::Worker, "Sibling").await;
  live_run(&harness, &sibling.id, "sibling-run").await;

  let report = child_report(&harness, &child.id, &parent.id, "held report").await;
  assert_eq!(parent_pending(&harness, &parent.id), 1, "the report stays pending");
  assert!(parent_runs(&harness, &parent.id).is_empty());

  // A fresh dispatcher is the restart: the in-memory hold is gone and the stored report remains.
  let reloaded = Arc::new(charliebot_tasks::dispatch::Dispatcher::new(
    Arc::clone(&harness.store),
    Arc::clone(&harness.features),
    harness.completion.clone(),
    harness.completion.clone(),
  ));
  reloaded.set_executor(Some(Arc::new(ScriptedExecutor::new(
    Arc::clone(&harness.store),
    &reloaded,
    vec![RunOutcomeKind::Success],
  ))));
  reloaded.dispatch_pending(&parent.id).await.expect("boot dispatch runs");

  let runs = parent_runs(&harness, &parent.id);
  assert_eq!(runs.len(), 1);
  assert!(runs[0].input_event_ids.contains(&report));
}

#[tokio::test(start_paused = true)]
async fn a_sequence_driven_parent_is_not_held() {
  let harness = Harness::with_registrations(|registry| {
    registry.sequence_controller("synthetic-scheduled", Arc::new(ScheduledOwner))
  });
  harness.install_executor(vec![RunOutcomeKind::Success; 4]);
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  mark_scheduled(&harness, &parent.id).await;
  let child = harness.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  let sibling =
    harness.create_task("sibling", Some(&parent.id), TaskProfile::Worker, "Sibling").await;
  live_run(&harness, &sibling.id, "sibling-run").await;

  child_report(&harness, &child.id, &parent.id, "round report").await;

  let runs = parent_runs(&harness, &parent.id);
  assert_eq!(runs.len(), 1, "a sequence-driven parent keeps today's timing");
}

#[tokio::test(start_paused = true)]
async fn a_sequence_childs_report_waits_for_an_ordinary_parent() {
  let harness = Harness::new();
  harness.install_executor(vec![RunOutcomeKind::Success; 4]);
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = harness.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;
  sequence_run(&harness, &child.id, "iteration-1").await;
  let sibling =
    harness.create_task("sibling", Some(&parent.id), TaskProfile::Worker, "Sibling").await;
  live_run(&harness, &sibling.id, "sibling-run").await;

  child_report(&harness, &child.id, &parent.id, "iteration report").await;

  assert!(parent_runs(&harness, &parent.id).is_empty());
  tokio::time::sleep(Duration::from_secs(121)).await;
  assert_eq!(parent_runs(&harness, &parent.id).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_report_with_no_sibling_running_dispatches_at_once() {
  let harness = Harness::new();
  harness.install_executor(vec![RunOutcomeKind::Success; 4]);
  let parent = harness.create_task("parent", None, TaskProfile::Manager, "Parent").await;
  let child = harness.create_task("child", Some(&parent.id), TaskProfile::Worker, "Child").await;

  child_report(&harness, &child.id, &parent.id, "lone report").await;

  let runs = parent_runs(&harness, &parent.id);
  assert_eq!(runs.len(), 1, "with no other child running the turn starts at once");
}
