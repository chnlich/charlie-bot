use super::replay::{
  replay_followups_with_records, replay_review_facts_until, resume_spawn_callback,
};
use super::shared::SLOW_RECOVERY_STEP_MS;
use super::*;
use crate::review_supersession::review_superseded;
use crate::task_runtime::TaskRuntime;
use crate::test_fixtures;
use anyhow::anyhow;
use charliebot_core::parallel_walk;
use charliebot_core::test_support::LogCapture;
use charliebot_services::RuntimeHooks;
use charliebot_store::layout;
use charliebot_store::metadata::{TaskProfile, TaskSpec};
use charliebot_store::run_records::{self, RunOutcome, RunOutcomeKind, SequenceRef};
use charliebot_store::{CreateTask, HistoryWork, Store, TaskCaller};
use serde_json::{Map, Value, json};
use std::io::Write;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

const QUEUED_RUN_ID: &str = "synthetic-queued-run";

fn run(id: &str, kind: RunKind, started_at: Option<&str>) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: id.to_string(),
    session_id: "synthetic-node".to_string(),
    kind,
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
    started_at: started_at.map(|text| UtcDateTime::parse(text).expect("the synthetic time parses")),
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

#[test]
fn a_review_is_owed_only_to_the_newest_unfollowed_work_run_of_an_open_task() {
  let older = run("older", RunKind::Work, Some("2026-10-18T10:00:00Z"));
  let newest = run("newest", RunKind::Work, Some("2026-10-18T11:00:00Z"));
  let runs = [older.clone(), newest.clone()];
  assert!(replay_owes_review(true, &runs, &newest));
  assert!(!replay_owes_review(true, &runs, &older));
  assert!(!replay_owes_review(false, &runs, &newest), "a closed task owes no review");
}

#[test]
fn a_work_run_with_a_reservation_and_no_start_time_counts_as_a_follower() {
  let reserved = run("reserved", RunKind::Work, None);
  let finished = run("finished", RunKind::Work, Some("2026-10-18T10:00:00Z"));
  assert!(!replay_owes_review(true, &[reserved.clone(), finished.clone()], &finished));
  assert!(!replay_owes_review(true, &[reserved.clone(), finished], &reserved));
}

#[test]
fn a_review_is_superseded_by_a_later_live_or_ended_review_of_its_own_work_run() {
  let review = |id: &str, work: &str, started_at: Option<&str>| RunRecord {
    review_of_run_id: Some(work.to_string()),
    ..run(id, RunKind::Review, started_at)
  };
  let all_succeeded = |_: &str| Ok(Some(RunOutcomeKind::Success));
  let newest_failed = |id: &str| {
    Ok(Some(if id == "newest" { RunOutcomeKind::Failed } else { RunOutcomeKind::Success }))
  };
  let older = review("older", "work", Some("2026-10-18T10:00:00Z"));
  let newest = review("newest", "work", Some("2026-10-18T11:00:00Z"));
  let other_work = review("other", "elsewhere", Some("2026-10-18T12:00:00Z"));
  let runs = [older.clone(), newest.clone(), other_work.clone()];
  assert!(review_superseded(&older, &runs, all_succeeded).unwrap());
  assert!(!review_superseded(&newest, &runs, all_succeeded).unwrap());
  assert!(
    !review_superseded(&other_work, &runs, all_succeeded).unwrap(),
    "a review of another work run supersedes nothing"
  );
  assert!(
    !review_superseded(&older, &runs, newest_failed).unwrap(),
    "a later review that failed supersedes nothing, so the earlier success keeps its follow-up"
  );

  let reserved = review("reserved", "work", None);
  assert!(
    review_superseded(&older, &[older.clone(), reserved.clone()], all_succeeded).unwrap(),
    "an unstarted successful review is a later one"
  );
  assert!(
    !review_superseded(&reserved, &[older.clone(), reserved.clone()], all_succeeded).unwrap(),
    "an unstarted review follows no start"
  );
  let other_reserved = review("reserved-2", "work", None);
  assert!(
    !review_superseded(&reserved, &[reserved.clone(), other_reserved.clone()], all_succeeded)
      .unwrap(),
    "two unstarted reviews supersede neither, so each keeps its replay"
  );

  let launched =
    |id: &str| RunRecord { pid: Some(4242), ..review(id, "work", Some("2026-10-18T12:00:00Z")) };
  let live_later = [older.clone(), launched("live")];
  let no_outcome = |_: &str| Ok(None);
  assert!(
    review_superseded(&older, &live_later, no_outcome).unwrap(),
    "a later launched review that has not ended is live, so the earlier review's replay sends nothing"
  );
  let interrupted = |id: &str| {
    Ok(Some(if id == "live" { RunOutcomeKind::Interrupted } else { RunOutcomeKind::Success }))
  };
  assert!(
    review_superseded(&older, &live_later, interrupted).unwrap(),
    "a later review that ended interrupted reports its own outcome, so the earlier review owes no follow-up"
  );
  let unlaunched_later = [older.clone(), review("queued", "work", Some("2026-10-18T12:00:00Z"))];
  assert!(
    !review_superseded(&older, &unlaunched_later, no_outcome).unwrap(),
    "a later review that never launched has no process to end, so the earlier review still reports"
  );
  let launched_failed = |id: &str| {
    Ok(Some(if id == "live" { RunOutcomeKind::Failed } else { RunOutcomeKind::Success }))
  };
  assert!(
    !review_superseded(&older, &live_later, launched_failed).unwrap(),
    "a later review that failed supersedes nothing"
  );
}

#[test]
fn replay_review_scan_checks_each_run_and_stops_at_the_requested_count() {
  let runs = [
    run("older", RunKind::Work, Some("2026-10-18T10:00:00Z")),
    run("newest", RunKind::Work, Some("2026-10-18T11:00:00Z")),
    run("review", RunKind::Review, Some("2026-10-18T12:00:00Z")),
  ];
  let mut checks = 0;
  let facts = replay_review_facts_until(&runs, &mut || {
    checks += 1;
    checks == 2
  });

  assert!(facts.is_none(), "the stopped scan publishes no partial review index");
  assert_eq!(checks, 2, "the review walk checks before each run record");
}

#[test]
fn replay_review_index_checks_stop_during_the_unique_run_pass() {
  let runs = [
    run("older", RunKind::Work, Some("2026-10-18T10:00:00Z")),
    run("newest", RunKind::Work, Some("2026-10-18T11:00:00Z")),
    run("review", RunKind::Review, Some("2026-10-18T12:00:00Z")),
  ];
  let mut checks = 0;
  let facts = replay_review_facts_until(&runs, &mut || {
    checks += 1;
    checks == 5
  });

  assert!(facts.is_none(), "the stop also interrupts the pass over unique work runs");
  assert_eq!(checks, 5, "the unique-run pass checks before each summary entry");
}

#[test]
fn replay_review_index_answers_all_runs_after_one_scan() {
  let runs = [
    run("older", RunKind::Work, Some("2026-10-18T10:00:00Z")),
    run("newest", RunKind::Work, Some("2026-10-18T11:00:00Z")),
    run("review", RunKind::Review, Some("2026-10-18T12:00:00Z")),
  ];
  let mut checks = 0;
  let facts = replay_review_facts_until(&runs, &mut || {
    checks += 1;
    false
  })
  .unwrap();

  assert_eq!(checks, 7, "both review scans check each run and the end of each scan");
  for run in &runs {
    assert_eq!(facts.owes_review(true, run), replay_owes_review(true, &runs, run));
    assert_eq!(facts.owes_review(false, run), replay_owes_review(false, &runs, run));
  }
  let outside = run("outside", RunKind::Work, Some("2026-10-18T11:30:00Z"));
  assert_eq!(facts.owes_review(true, &outside), replay_owes_review(true, &runs, &outside));

  let duplicate_ids = [
    run("same", RunKind::Work, Some("2026-10-18T10:00:00Z")),
    run("same", RunKind::Work, None),
    run("other", RunKind::Work, Some("2026-10-18T11:00:00Z")),
  ];
  let facts = replay_review_facts_until(&duplicate_ids, &mut || false).unwrap();
  for run in &duplicate_ids {
    assert_eq!(facts.owes_review(true, run), replay_owes_review(true, &duplicate_ids, run));
  }
}

#[test]
fn the_closed_task_stop_id_is_the_launch_paths_id() {
  assert_eq!(closed_task_stop_request_id("run-1"), "closed-task:run-1");
}

#[tokio::test]
async fn the_retry_repeats_out_of_space_rounds_and_stops_at_the_first_clean_round() {
  let mut rounds = 0;
  let result = retry_while_out_of_space(Duration::ZERO, "synthetic-node", Some("run-1"), || {
    rounds += 1;
    let round = rounds;
    async move {
      if round < 3 {
        Err(
          anyhow::Error::new(io::Error::from_raw_os_error(libc::ENOSPC))
            .context("landing the end record"),
        )
      } else {
        Ok(())
      }
    }
  })
  .await;
  assert!(result.is_ok());
  assert_eq!(rounds, 3);
}

#[tokio::test]
async fn the_retry_ends_on_a_non_space_error_without_a_second_round() {
  let mut rounds = 0;
  let result = retry_while_out_of_space(Duration::ZERO, "synthetic-node", Some("run-1"), || {
    rounds += 1;
    async { Err(anyhow!("synthetic defect in the end path")) }
  })
  .await;
  assert!(result.is_err());
  assert_eq!(rounds, 1);
}

#[tokio::test]
async fn a_retry_waits_for_its_triggering_run_to_leave_the_launch_set() {
  let driven = Arc::new(std::sync::atomic::AtomicBool::new(true));
  let release = Arc::clone(&driven);
  tokio::spawn(async move {
    tokio::time::sleep(DRIVEN_RUN_RELEASE_POLL_INTERVAL * 2).await;
    release.store(false, std::sync::atomic::Ordering::Release);
  });

  wait_for_triggering_run_release(|| driven.load(std::sync::atomic::Ordering::Acquire)).await;

  assert!(!driven.load(std::sync::atomic::Ordering::Acquire));
}

/// A fresh synthetic home whose startup state holds the task execution runtime, as the startup step
/// builds it. The task objects over an empty home, as the server's wiring builds them.
async fn startup_features() -> (tempfile::TempDir, Arc<TaskRuntime>) {
  let home = tempfile::tempdir().expect("temporary directory exists");
  std::fs::write(
    home.path().join("config.yaml"),
    charliebot_services::test_home::config_with_workspace(home.path(), ""),
  )
  .expect("the synthetic config is written");
  let mut hooks = RuntimeHooks::new();
  crate::test_support::empty_memory::register(&mut hooks)
    .expect("the memory entries reader registers");
  let features = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
  let tasks = crate::test_support::task_runtime_over(features);
  (home, tasks)
}

/// Creates an open task holding one queued run of `sequence_kind`, which no controller launches or
/// claims.
async fn queue_sequence_run(
  features: &Arc<FeatureContext>,
  sequence_kind: &str,
  run_kind: RunKind,
) -> String {
  let store = &features.store;
  let task = store
    .create_task(
      CreateTask {
        request_id: "synthetic-task-create".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic task".to_string()),
        backend: Some("synthetic-backend".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("the task node is created");
  let sequence_ref = SequenceRef {
    kind: sequence_kind.to_string(),
    owner_ref: "synthetic-owner".to_string(),
    position: 0,
  };
  let queued = RunRecord {
    session_id: task.id.clone(),
    sequence_ref: Some(sequence_ref),
    ..run(QUEUED_RUN_ID, run_kind, None)
  };
  let guard = store.control_lock().await;
  store
    .register_run_locked(&guard, &task.id, queued, None)
    .await
    .expect("the queued run registers");
  task.id
}

/// One node pass over `session_id`, run with the task objects' adapter as the boot pass runs it.
async fn node_pass(tasks: &TaskRuntime, session_id: &str) -> anyhow::Result<()> {
  reconcile_node(&tasks.features, &tasks.adapter, session_id, &mut PassCounters::default(), None)
    .await
}

/// Create an open synthetic worker of `task_type` under `parent_id`.
async fn synthetic_worker_child(
  features: &Arc<FeatureContext>,
  parent_id: &str,
  request_id: &str,
  task_type: TaskType,
) -> String {
  features
    .store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: Some(parent_id.to_string()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec {
          goal: "synthetic implementation".to_string(),
          repo_path: Some("/synthetic/repo".to_string()),
          task_type: Some(task_type),
          ..TaskSpec::default()
        }),
        name: Some(request_id.to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the synthetic worker child is created")
    .id
}

/// Seal the log's facts while the event cache is cold, then drop the cache, as a recovery eviction
/// does. The first eviction clears a cache that the test's own appends and deliveries warmed.
fn seal_and_evict(features: &Arc<FeatureContext>, session_id: &str) {
  features.store.evict_recovery_history(session_id);
  let scan =
    features.store.scan_live_facts(session_id).unwrap().expect("the history scan completes");
  assert!(features.store.seal_scanned_facts(session_id, &scan).unwrap());
  features.store.evict_recovery_history(session_id);
}

/// Append `line`, one complete log line, to the chat log of `session_id` as a writer outside the
/// store does. The store's own append encodes the line through the test profile's unoptimized
/// serializer, about 80 ms per 4 MiB event. The session's cache is dropped first, so the next read
/// takes the line from the file.
fn append_raw_chat_line(store: &charliebot_store::Store, session_id: &str, line: &str) {
  store.evict_recovery_history(session_id);
  let mut log = std::fs::OpenOptions::new()
    .create(true)
    .append(true)
    .open(store.chat_events_path(session_id))
    .expect("the chat log opens for append");
  log.write_all(line.as_bytes()).expect("the history line is appended");
}

#[tokio::test]
async fn locked_child_report_replay_uses_the_recipient_id_index() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let parent = test_fixtures::manager_session(
    features,
    "locked-report-parent",
    "fable",
    None,
    "claude-locked-parent",
  )
  .await;
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "locked-report-child".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic report child".to_string()),
        backend: Some("fable".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  let source = features
    .store
    .append_chat_event(
      &child.id,
      json!({"id": "close-locked", "type": "task_closed", "outcome": "completed"}),
    )
    .await
    .unwrap();
  let guard = features.store.control_lock().await;
  let (first, created) = tasks
    .dispatch
    .deliver_child_report_locked(
      &guard,
      &child.id,
      source.clone(),
      "completed",
      "done",
      None,
      Some(&parent.id),
    )
    .await
    .unwrap();
  assert!(created);

  for session_id in [&child.id, &parent.id] {
    seal_and_evict(features, session_id);
  }
  let before = features.store.history_work();

  let (replayed, created) = tasks
    .dispatch
    .deliver_child_report_locked(
      &guard,
      &child.id,
      source,
      "completed",
      "done",
      None,
      Some(&parent.id),
    )
    .await
    .unwrap();

  assert!(!created, "a report that survived the restart is not appended twice");
  assert_eq!(replayed, test_fixtures::stored_form(&first));
  let after = features.store.history_work();
  assert_eq!(after.file_reads - before.file_reads, 0, "the id index reads no whole chat log");
  assert_eq!(
    after.event_history_views - before.event_history_views,
    0,
    "the id index creates no event view"
  );
}

#[tokio::test]
async fn pending_report_recovery_uses_the_recipient_id_index() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let parent = test_fixtures::manager_session(
    features,
    "pending-report-parent",
    "fable",
    None,
    "claude-pending-parent",
  )
  .await;
  features
    .store
    .append_chat_event(
      &parent.id,
      json!({"id":"large-parent-history", "type":"assistant", "content":"x".repeat(256 * 1024)}),
    )
    .await
    .unwrap();
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "pending-report-child".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic report child".to_string()),
        backend: Some("fable".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .unwrap();
  let guard = features.store.control_lock().await;
  features
    .store
    .append_control_fact(
      &guard,
      &child.id,
      json!({
        "id":"pending-close",
        "type":"task_closed",
        "outcome":"completed",
        "report_to":parent.id,
        "summary":"synthetic completed work",
      }),
    )
    .await
    .unwrap();
  features
    .store
    .append_control_fact(&guard, &parent.id, json!({"type":"task_closed", "outcome":"completed"}))
    .await
    .unwrap();
  drop(guard);
  for session_id in [&parent.id, &child.id] {
    seal_and_evict(features, session_id);
  }
  let before = features.store.history_work();

  // The walk runs each pass under the aggregator hold, so the report pass builds no aggregator.
  let delivered =
    charliebot_store::hold_aggregator_builds(tasks.dispatch.recover_pending_reports(&child.id))
      .await
      .unwrap();
  let replayed =
    charliebot_store::hold_aggregator_builds(tasks.dispatch.recover_pending_reports(&child.id))
      .await
      .unwrap();

  let after = features.store.history_work();
  assert_eq!(delivered.len(), 1, "recovery delivers the missing close report");
  assert!(replayed.is_empty(), "recovery does not deliver the report twice");
  assert_eq!(after.file_reads - before.file_reads, 0, "report recovery loads no whole chat log");
  assert_eq!(after.full_folds - before.full_folds, 0, "report recovery uses the sealed facts");
  assert_eq!(
    after.event_history_views - before.event_history_views,
    0,
    "report recovery creates no history view"
  );
  assert_eq!(
    after.stored_events_parsed - before.stored_events_parsed,
    0,
    "report recovery looks up no stored event"
  );

  let report_id =
    delivered[0].get("id").and_then(charliebot_store::compact::CompactValue::as_str).unwrap();
  assert_eq!(
    features
      .store
      .load_all_facts_view_sync(&parent.id)
      .unwrap()
      .iter()
      .filter(|event| event.get("id").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(report_id))
      .count(),
    1,
    "the recipient keeps one durable report"
  );
}

/// A close report already stored with its recipient is not redelivered, and the stored check parses
/// no stored event. The report's id sits on a chat-content event, the shape the id index keeps as id
/// and type: `stored_event_sync` answers it by scanning the archives and the live log for the
/// content, which the presence check does not need.
#[tokio::test]
async fn an_archived_stored_report_is_not_redelivered_or_scanned() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let parent = test_fixtures::manager_session(
    features,
    "archived-report-parent",
    "fable",
    None,
    "claude-archived-report-parent",
  )
  .await;
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "archived-report-child".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic report child".to_string()),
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
    .append_chat_event(
      &child.id,
      json!({
        "id":"archived-close",
        "type":"task_closed",
        "outcome":"completed",
        "report_to":parent.id,
        "summary":"synthetic completed work",
      }),
    )
    .await
    .unwrap();
  let report_id = charliebot_store::control_events::stable_child_report_id(
    &child.id,
    "archived-close",
    &parent.id,
  );
  features
    .store
    .append_chat_event(
      &parent.id,
      json!({"id": report_id, "type": "assistant", "content": "the stored report's id"}),
    )
    .await
    .unwrap();
  let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
  features
    .store
    .archive_events_before(&parent.id, far_future)
    .await
    .unwrap()
    .expect("the parent history moves to an archive");
  for session_id in [&parent.id, &child.id] {
    seal_and_evict(features, session_id);
  }
  let before = features.store.history_work();

  let delivered =
    charliebot_store::hold_aggregator_builds(tasks.dispatch.recover_pending_reports(&child.id))
      .await
      .unwrap();

  let after = features.store.history_work();
  assert!(delivered.is_empty(), "the stored report is not redelivered");
  assert_eq!(
    after.stored_events_parsed - before.stored_events_parsed,
    0,
    "the stored check parses no stored event"
  );
  assert_eq!(after.file_reads - before.file_reads, 0, "report recovery loads no whole chat log");
  assert_eq!(
    after.event_history_views - before.event_history_views,
    0,
    "report recovery creates no history view"
  );
}

/// A recipient whose task facts do not fold still answers the stored-report check the way
/// `stored_event_sync` does: it warns, scans the files, and recovery delivers nothing for a report
/// that is stored.
#[tokio::test]
async fn an_unfoldable_recipient_still_answers_the_stored_report_check() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let parent = test_fixtures::manager_session(
    features,
    "unfoldable-report-parent",
    "fable",
    None,
    "claude-unfoldable-report-parent",
  )
  .await;
  let child = features
    .store
    .create_task(
      CreateTask {
        request_id: "unfoldable-report-child".to_string(),
        task_parent_id: Some(parent.id.clone()),
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic report child".to_string()),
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
    .append_chat_event(
      &child.id,
      json!({
        "id":"unfoldable-close",
        "type":"task_closed",
        "outcome":"completed",
        "report_to":parent.id,
        "summary":"synthetic completed work",
      }),
    )
    .await
    .unwrap();
  let report_id = charliebot_store::control_events::stable_child_report_id(
    &child.id,
    "unfoldable-close",
    &parent.id,
  );
  features
    .store
    .append_chat_event(
      &parent.id,
      json!({
        "id": report_id,
        "type": "child_report",
        "actor": "system",
        "source_session_id": child.id,
        "child_session_id": child.id,
        "child_event_id": "unfoldable-close",
        "outcome": "completed",
        "summary": "done",
        "result_refs": [],
      }),
    )
    .await
    .unwrap();
  // A malformed task_imported fact keeps the parent's task facts from folding.
  features
    .store
    .append_chat_event(
      &parent.id,
      json!({"id": "bad-import", "type": "task_imported", "pending_inputs": "nope"}),
    )
    .await
    .unwrap();
  let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
  features
    .store
    .archive_events_before(&parent.id, far_future)
    .await
    .unwrap()
    .expect("the parent history moves to an archive");
  for session_id in [&parent.id, &child.id] {
    seal_and_evict(features, session_id);
  }
  assert!(features.store.node_facts(&parent.id).unwrap().task().is_err());

  let delivered =
    charliebot_store::hold_aggregator_builds(tasks.dispatch.recover_pending_reports(&child.id))
      .await
      .unwrap();

  assert!(delivered.is_empty(), "the stored report is not redelivered");
}

#[tokio::test]
async fn a_closed_worker_with_a_delivered_report_replays_without_loading_its_parent_history() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let store = &features.store;
  let parent = store
    .create_task(
      CreateTask {
        request_id: "recovery-large-parent".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic report recipient".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("the synthetic parent is created");
  let child_id =
    synthetic_worker_child(features, &parent.id, "recovery-large-child", TaskType::Implement).await;
  let parent_history = "x".repeat(4 * 1024 * 1024);
  let history_line = format!(
    "{{\"id\":\"large-parent-history\",\"type\":\"assistant\",\"timestamp\":\"2026-12-15T08:00:00Z\",\"content\":\"{parent_history}\"}}\n"
  );
  for session_id in [&parent.id, &child_id] {
    append_raw_chat_line(store, session_id, &history_line);
  }
  let run_id = "recovery-delivered-run";
  let guard = store.control_lock().await;
  let mut record = run(run_id, RunKind::Work, Some("2026-12-15T08:00:00Z"));
  record.session_id = child_id.clone();
  record.input_event_ids = vec!["large-parent-history".to_string()];
  record.repo_path = Some("/synthetic/repo".to_string());
  store
    .register_run_locked(&guard, &child_id, record, None)
    .await
    .expect("the failed run is registered");
  store
    .record_finish_locked(
      &guard,
      &child_id,
      run_id,
      RunOutcome {
        outcome: RunOutcomeKind::Failed,
        input_event_ids: vec!["large-parent-history".to_string()],
        exit_code: Some(1),
        ended_at: None,
        error: Some("synthetic run failure".to_string()),
      },
    )
    .await
    .expect("the synthetic run finishes");
  drop(guard);
  let source = store
    .load_all_facts(&child_id)
    .unwrap()
    .into_iter()
    .find(|event| {
      event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(charliebot_core::event_types::RUN_FINISHED)
        && event.get("run_id").and_then(charliebot_store::compact::CompactValue::as_str)
          == Some(run_id)
    })
    .expect("the run finish event is recorded");
  let guard = store.control_lock().await;
  let (delivered, created) = tasks
    .dispatch
    .deliver_child_report_locked(
      &guard,
      &child_id,
      source,
      "failed",
      "synthetic run failure",
      None,
      Some(&parent.id),
    )
    .await
    .expect("the failed run report is delivered before recovery");
  assert!(created);
  store
    .append_control_fact(&guard, &child_id, json!({"type":"task_closed", "outcome":"completed"}))
    .await
    .expect("the worker closes after its report is delivered");
  drop(guard);

  seal_and_evict(features, &parent.id);
  seal_and_evict(features, &child_id);
  let before = store.history_work();

  charliebot_store::hold_aggregator_builds(node_pass(&tasks, &child_id))
    .await
    .expect("the recovery walk completes");

  let after = store.history_work();
  assert_eq!(after.file_reads - before.file_reads, 0, "replay does not load either whole chat log");
  assert_eq!(after.full_folds - before.full_folds, 0, "replay uses the sealed task facts");
  assert_eq!(
    after.event_history_views - before.event_history_views,
    0,
    "replay creates no whole-history view"
  );
  let reports = store
    .load_all_facts_view_sync(&parent.id)
    .unwrap()
    .iter()
    .filter(|event| {
      event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(charliebot_core::event_types::CHILD_REPORT)
        && event.get("child_session_id").and_then(charliebot_store::compact::CompactValue::as_str)
          == Some(child_id.as_str())
    })
    .cloned()
    .collect::<Vec<_>>();
  assert_eq!(
    reports,
    [test_fixtures::stored_form(&delivered)],
    "the report already delivered before recovery remains the only report"
  );
}

/// A declared stop that a later successful run follows asks the parent's history whether that run already reported. A
/// closed worker owes nothing, so its replay must not read that history; an open one sends its report once.
#[tokio::test]
async fn a_declared_stop_replay_reads_the_parent_history_only_for_an_open_worker() {
  for closed in [true, false] {
    let (_home, tasks) = startup_features().await;
    let features = &tasks.features;
    let store = &features.store;
    let parent = store
      .create_task(
        CreateTask {
          request_id: "declared-stop-parent".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("Synthetic report recipient".to_string()),
          backend: Some("synthetic".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::Operator,
        Map::new(),
      )
      .await
      .unwrap();
    let child_id =
      synthetic_worker_child(features, &parent.id, "declared-stop-child", TaskType::Implement)
        .await;
    let history = "x".repeat(4 * 1024 * 1024);
    append_raw_chat_line(
      store,
      &parent.id,
      &format!("{{\"id\":\"large-history\",\"type\":\"assistant\",\"content\":\"{history}\"}}\n"),
    );
    let guard = store.control_lock().await;
    for (run_id, started_at) in
      [("stopped-run", "2026-12-15T08:00:00Z"), ("later-run", "2026-12-15T09:00:00Z")]
    {
      let mut record = run(run_id, RunKind::Work, Some(started_at));
      record.session_id = child_id.clone();
      store.register_run_locked(&guard, &child_id, record, None).await.unwrap();
      store
        .record_finish_locked(&guard, &child_id, run_id, RunOutcome::new(RunOutcomeKind::Success))
        .await
        .unwrap();
    }
    if closed {
      store
        .append_control_fact(
          &guard,
          &child_id,
          json!({"type":"task_closed", "outcome":"cancelled"}),
        )
        .await
        .unwrap();
    }
    drop(guard);
    let run_dir = store.run_dir(&child_id, "stopped-run");
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
      run_dir.join(charliebot_store::run_conclusion::REPORT_FILE_NAME),
      "BLOCKED: approve the login\n",
    )
    .unwrap();
    seal_and_evict(features, &parent.id);
    seal_and_evict(features, &child_id);

    // Only the stopped run replays: the later run's own follow-up is not under test.
    let records = [store.read_run_sync(&child_id, "stopped-run").unwrap().unwrap()];
    let replay = async || {
      replay_followups_with_records(
        features,
        &tasks.adapter,
        &child_id,
        &mut PassCounters::default(),
        &records,
        None,
        None,
      )
      .await
      .unwrap();
    };
    let before = store.history_work();
    replay().await;
    let read_bytes = store.history_work().file_read_bytes - before.file_read_bytes;
    replay().await;

    let reports = store
      .load_all_facts_view_sync(&parent.id)
      .unwrap()
      .iter()
      .filter(|event| {
        event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
          == Some(charliebot_core::event_types::CHILD_REPORT)
      })
      .count();
    if closed {
      assert_eq!(read_bytes, 0, "a closed worker's replay reads no history");
      assert_eq!(reports, 0);
    } else {
      assert_eq!(reports, 1, "an open worker's report is sent exactly once");
    }
  }
}

/// Measure the old whole-history report check against the indexed recovery walk on a 700 MB parent
/// log and 20 children.
#[tokio::test]
#[ignore = "integration"]
async fn recovery_walk_uses_indexed_reports_for_twenty_children_of_a_700mb_parent() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let store = &features.store;
  let parent = store
    .create_task(
      CreateTask {
        request_id: "recovery-benchmark-parent".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic benchmark parent".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("the benchmark parent is created");
  store.evict_recovery_history(&parent.id);
  let path = store.chat_events_path(&parent.id);
  // About 1 KB per event, as a chat log holds them: a whole read parses every event, so its cost
  // follows the count.
  let file = std::fs::OpenOptions::new().append(true).open(&path).expect("the parent log opens");
  let mut log = std::io::BufWriter::new(file);
  let content = "x".repeat(1000);
  let target_bytes = 700 * 1024 * 1024;
  let mut written = 0usize;
  let mut events = 0usize;
  while written < target_bytes {
    let line = format!(
      "{{\"id\":\"history-{events:07}\",\"type\":\"assistant\",\"content\":\"{content}\"}}\n"
    );
    log.write_all(line.as_bytes()).expect("a parent history event is written");
    written += line.len();
    events += 1;
  }
  let file = log.into_inner().expect("the parent log flushes");
  file.sync_all().expect("the parent log is durable");
  drop(file);
  seal_and_evict(features, &parent.id);

  let mut children = Vec::with_capacity(20);
  for index in 0..20 {
    let child_id = synthetic_worker_child(
      features,
      &parent.id,
      &format!("recovery-benchmark-child-{index:02}"),
      TaskType::Implement,
    )
    .await;
    let guard = store.control_lock().await;
    store
      .append_control_fact(
        &guard,
        &child_id,
        json!({
          "type":"task_closed",
          "outcome":"completed",
          "report_to":parent.id,
          "summary":format!("synthetic child result {index}"),
        }),
      )
      .await
      .expect("the child closes with a report recipient");
    drop(guard);
    seal_and_evict(features, &child_id);
    children.push(child_id);
  }
  let guard = store.control_lock().await;
  store
    .append_control_fact(&guard, &parent.id, json!({"type":"task_closed", "outcome":"completed"}))
    .await
    .expect("the benchmark parent closes");
  drop(guard);
  seal_and_evict(features, &parent.id);

  let before = store.history_work();
  let started = std::time::Instant::now();
  let mut child_ms = Vec::with_capacity(children.len());
  for child_id in &children {
    let child_started = std::time::Instant::now();
    charliebot_store::hold_aggregator_builds(node_pass(&tasks, child_id))
      .await
      .expect("the child recovery pass completes");
    child_ms.push(child_started.elapsed().as_millis());
  }
  let elapsed = started.elapsed();
  let after = store.history_work();
  let delivered_text = std::fs::read_to_string(&path).expect("the parent log reads back");
  assert_eq!(
    delivered_text.matches("synthetic child result").count(),
    children.len(),
    "each child's report reaches the parent once"
  );
  let file_reads = after.file_reads - before.file_reads;
  let file_read_bytes = after.file_read_bytes - before.file_read_bytes;
  let history_views = after.event_history_views - before.event_history_views;
  println!(
    "synthetic_recovery_walk parent_log_bytes={} parent_events={} children={} elapsed_ms={} child_ms={:?} file_reads={} file_read_bytes={} event_history_views={} full_folds={} folded_events={} node_state_full_folds={} node_state_folded_events={}",
    std::fs::metadata(&path).unwrap().len(),
    events,
    children.len(),
    elapsed.as_millis(),
    child_ms,
    file_reads,
    file_read_bytes,
    history_views,
    after.full_folds - before.full_folds,
    after.folded_events - before.folded_events,
    after.node_state_full_folds - before.node_state_full_folds,
    after.node_state_folded_events - before.node_state_folded_events,
  );
  assert_eq!(file_reads, 0, "the recovery walk loads no whole chat log");
  assert_eq!(history_views, 0, "the recovery walk creates no whole-history views");
  let report_count = store
    .load_all_facts_view_sync(&parent.id)
    .unwrap()
    .iter()
    .filter(|event| {
      event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(charliebot_core::event_types::CHILD_REPORT)
    })
    .count();
  assert_eq!(report_count, 20, "each child report is delivered once");
}

#[tokio::test]
async fn a_walk_batch_keeps_each_result_in_order_and_ends_at_a_stop() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let store = &features.store;
  let count = parallel_walk::MIN_ITEMS + 2;
  let mut candidates = Vec::with_capacity(count);
  for index in 0..count {
    let session_id = format!("batch-{index:03}");
    let dir = store.session_dir(&session_id);
    std::fs::create_dir_all(layout::data_dir(&dir)).expect("the data directory exists");
    let events = if index % 7 == 0 {
      "{\"id\": \"e1\", \"type\": \"task_created\", \"actor\": \"user\"}\n"
    } else {
      "{\"id\": \"e1\", \"type\": \"user\", \"content\": \"hello\"}\n"
    };
    std::fs::write(layout::chat_events_path(&dir), events).expect("the event log is written");
    if index % 11 == 0 {
      std::fs::create_dir_all(store.run_dir(&session_id, "run-1"))
        .expect("the run directory exists");
    }
    let meta = SessionMetadata::new(session_id.clone(), "Batch session", TaskProfile::Manager);
    candidates.push(FullPassSession { session_id, meta, completed_before: None, quiet: false });
  }
  let stop = StartupStop::default();
  let proved = parallel_walk::map_until(&candidates, &|| stop.is_cancelled(), |candidate| {
    store.has_no_task_node(&candidate.meta)
  })
  .expect("no stop request arrived");
  assert_eq!(proved.len(), candidates.len(), "every candidate keeps its proof");
  let numbered_proofs = proved.into_iter().zip(&candidates).enumerate();
  for (index, (proved, candidate)) in numbered_proofs {
    let sequential =
      store.has_no_task_node(&candidate.meta).expect("the sequential proof reads the session");
    assert_eq!(proved.expect("the batch proof reads the session"), sequential, "candidate {index}");
    assert_eq!(sequential, index % 7 != 0 && index % 11 != 0, "candidate {index}");
  }

  // A worker checks the stop before each item it takes, so a stop ends the batch with the later
  // items unread.
  let taken = std::sync::atomic::AtomicUsize::new(0);
  let stopped = parallel_walk::map_until(&candidates, &|| stop.is_cancelled(), |_| {
    taken.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    stop.cancel();
  });
  assert!(stopped.is_none(), "a stopped batch returns no results");
  let taken = taken.into_inner();
  assert!(
    taken < candidates.len(),
    "the stop ended the batch after {taken} of {} items",
    candidates.len()
  );
}

#[tokio::test]
async fn startup_stop_cancels_one_in_flight_node_before_completion() {
  let stop = StartupStop::default();
  let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
  let completion_count = Arc::clone(&completed);
  let pass_stop = stop.clone();
  let pass = tokio::spawn(async move {
    reconcile_node_until_stopped(&pass_stop, async move {
      std::future::pending::<()>().await;
      completion_count.fetch_add(1, Ordering::SeqCst);
    })
    .await
  });

  stop.cancel();

  assert_eq!(pass.await.unwrap(), None);
  assert_eq!(completed.load(Ordering::SeqCst), 0, "the cancelled node pass never completes");
}

/// The boot pass folds a node that needs no work from its fact scan: it loads no event log and
/// keeps none, so a later fact read answers from the seal and the first content read loads the log.
#[tokio::test]
#[ignore = "integration"]
async fn boot_recovery_folds_a_quiet_node_from_its_fact_scan_and_keeps_no_event_list() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let node = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-retained-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic retained node".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .unwrap();
  let adapter = Arc::clone(&tasks.adapter);
  let before = features.store.history_work();

  reconcile_task_tree(features, &adapter).await.unwrap();

  let after_recovery = features.store.history_work();
  assert_eq!(
    after_recovery.file_reads, before.file_reads,
    "the pass reads the node's facts from its scan"
  );
  assert_eq!(features.store.task_state(&node.id).unwrap(), "open");
  assert_eq!(
    features.store.history_work().file_reads,
    after_recovery.file_reads,
    "a later fact read uses the seal"
  );
  let events = features.store.load_chat_events_shared_sync(&node.id).unwrap();
  assert!(!events.is_empty());
  assert_eq!(
    features.store.history_work().file_reads,
    after_recovery.file_reads + 1,
    "the boot keeps no event list, so the first content read loads the log"
  );
  let log_bytes = std::fs::metadata(features.store.chat_events_path(&node.id)).unwrap().len();
  assert_eq!(
    features.store.history_work().file_read_bytes,
    after_recovery.file_read_bytes + log_bytes,
    "the read counts the log's bytes"
  );
}

/// Each event the test thread logs, rendered as the server's log renders it.
struct RenderedLines(Arc<std::sync::Mutex<Vec<String>>>);

impl charliebot_core::test_support::EventSink for RenderedLines {
  fn event(&self, event: &tracing::Event<'_>) {
    let line = charliebot_core::logging::render_line(event);
    self.0.lock().expect("the line capture is not poisoned").push(line);
  }
}

/// The `run_id` of every captured line that renders `event` from `module`, the emitting module the
/// rendered line's source location carries.
fn captured_run_ids(
  lines: &std::sync::Mutex<Vec<String>>,
  event: &str,
  module: &str,
) -> Vec<String> {
  lines
    .lock()
    .expect("the line capture is not poisoned")
    .iter()
    .filter(|line| line.contains(module))
    .filter_map(|line| charliebot_core::logline::parse(line))
    .filter(|row| row.event == event)
    .map(|row| row.field("run_id").expect("a delivery line names its run").to_string())
    .collect()
}

/// A run that ended before the last completed pass started was followed up by that pass, so the
/// boot replay serves it without re-running the delivery. The session's newest run keeps its full
/// follow-up: it is the one run a close request that arrived later acts on. A served run still
/// counts as a follow-up and still logs the line the delivery logs, so the walk's counters and log
/// items are a full replay's.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_serves_runs_that_ended_before_the_last_completed_pass() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let session_id = closed_worker_node(features, "synthetic-served-replay", 2).await;
  let adapter = Arc::clone(&tasks.adapter);
  let run_records =
    features.store.list_run_records_sync(&session_id).expect("the synthetic runs list");
  assert_eq!(run_records.len(), 2, "the fixture writes two runs");
  let newest = run_records.last().expect("the node holds two runs").id.clone();
  let last_end = run_records.last().and_then(|run| run.ended_at).expect("the synthetic run ended");
  let pass_started = UtcDateTime::from(last_end.into_inner() + time::Duration::seconds(1));

  let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
  let _capture =
    charliebot_core::test_support::install_events(Arc::new(RenderedLines(Arc::clone(&lines))));
  let mut served = PassCounters::default();
  replay_followups_with_records(
    features,
    &adapter,
    &session_id,
    &mut served,
    &run_records,
    Some(pass_started),
    None,
  )
  .await
  .expect("the served replay completes");
  assert_eq!(
    captured_run_ids(&lines, "worker_delivery_awaits_review", "tasks/recovery/replay.rs"),
    [run_records[0].id.clone()],
    "the older run's delivery line comes from the serving branch"
  );
  assert_eq!(
    captured_run_ids(&lines, "worker_delivery_awaits_review", "tasks/completion.rs"),
    [newest],
    "only the newest run keeps its full follow-up"
  );
  assert_eq!(served.followups, 2, "a served run still counts as a follow-up");
  assert_eq!(served.replay_served, 1, "the older run comes from the serving branch");

  lines.lock().expect("the line capture is not poisoned").clear();
  let mut full = PassCounters::default();
  replay_followups_with_records(
    features,
    &adapter,
    &session_id,
    &mut full,
    &run_records,
    None,
    None,
  )
  .await
  .expect("the full replay completes");
  assert_eq!(full.followups, served.followups, "both replays count the same follow-ups");
  assert_eq!(
    captured_run_ids(&lines, "worker_delivery_awaits_review", "tasks/completion.rs").len(),
    2,
    "a full replay follows up every run"
  );
}

/// A run whose follow-up could still land something keeps its full replay. An open task's worker
/// run can close the task, so it is never served. A manager turn a later run supersedes cannot act,
/// so an open task serves it too.
#[tokio::test]
#[ignore = "integration"]
async fn a_replay_serves_only_runs_whose_follow_up_has_nothing_left_to_land() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let adapter = Arc::clone(&tasks.adapter);

  let open_worker =
    synthetic_node(features, "synthetic-open-replay", TaskProfile::Worker, RunKind::Work, 2, false)
      .await;
  let open_records =
    features.store.list_run_records_sync(&open_worker).expect("the open node's runs list");
  let open_end = open_records.last().and_then(|run| run.ended_at).expect("the synthetic run ended");
  let open_pass = UtcDateTime::from(open_end.into_inner() + time::Duration::seconds(1));
  let mut open = PassCounters::default();
  replay_followups_with_records(
    features,
    &adapter,
    &open_worker,
    &mut open,
    &open_records,
    Some(open_pass),
    None,
  )
  .await
  .expect("the open node's replay completes");
  assert_eq!(open.followups, 2, "both runs are followed up");
  assert_eq!(open.replay_served, 0, "an open task's worker run keeps its full follow-up");

  let manager = synthetic_node(
    features,
    "synthetic-manager-replay",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    2,
    false,
  )
  .await;
  let manager_records =
    features.store.list_run_records_sync(&manager).expect("the manager node's runs list");
  let manager_end =
    manager_records.last().and_then(|run| run.ended_at).expect("the synthetic turn ended");
  let manager_pass = UtcDateTime::from(manager_end.into_inner() + time::Duration::seconds(1));
  let mut manager_replay = PassCounters::default();
  replay_followups_with_records(
    features,
    &adapter,
    &manager,
    &mut manager_replay,
    &manager_records,
    Some(manager_pass),
    None,
  )
  .await
  .expect("the manager node's replay completes");
  assert_eq!(manager_replay.followups, 2, "both manager turns are followed up");
  assert_eq!(
    manager_replay.replay_served, 1,
    "the superseded manager turn comes from the serving branch"
  );
}

/// A node pass at the slow threshold logs each step it ran in run order, a repeated step once, and
/// the whole-log reads the store made while it ran. A faster pass logs nothing.
#[tokio::test]
async fn a_slow_node_pass_logs_its_steps_and_whole_log_reads() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let node = features
    .store
    .create_task(
      CreateTask {
        request_id: "synthetic-slow-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Synthetic slow node".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .unwrap();
  let log_bytes = std::fs::metadata(features.store.chat_events_path(&node.id)).unwrap().len();
  let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
  let _capture =
    charliebot_core::test_support::install_events(Arc::new(RenderedLines(Arc::clone(&lines))));

  drop(NodePassTimer::start(&features.store, node.id.clone()));
  assert!(lines.lock().unwrap().is_empty(), "a pass under the threshold logs nothing");

  features.store.evict_recovery_history(&node.id);

  let mut timer = NodePassTimer::start(&features.store, node.id.clone());
  timer.started -= Duration::from_millis(SLOW_RECOVERY_STEP_MS);
  timer.steps.end("load_meta");
  features.store.prime_aggregator(&node.id).await.unwrap();
  timer.steps.end("replay_followups");
  timer.steps.end("replay_followups");
  timer.steps.end("dispatch_pending");
  let mut totals = StepTotals::default();
  totals.add(&timer.steps);
  totals.add(&timer.steps);
  drop(timer);

  // The walk's totals keep each step's reads with the step that made them, summed over the passes.
  let (step_ms, step_file_reads, step_file_read_bytes) = totals.texts();
  let names = |text: &str| {
    text.split(' ').map(|pair| pair.split_once('=').unwrap().0.to_string()).collect::<Vec<_>>()
  };
  assert_eq!(
    names(&step_ms),
    names(&step_file_reads),
    "every text lists the same steps in the same order"
  );
  assert_eq!(
    names(&step_ms),
    names(&step_file_read_bytes),
    "every text lists the same steps in the same order"
  );
  let value = |text: &str, step: &str| {
    text.split(' ').find_map(|pair| pair.strip_prefix(&format!("{step}="))).map(str::to_string)
  };
  assert_eq!(
    value(&step_file_reads, "replay_followups"),
    Some("2".to_string()),
    "{step_file_reads}"
  );
  assert_eq!(value(&step_file_reads, "load_meta"), Some("0".to_string()), "{step_file_reads}");
  assert_eq!(
    value(&step_file_read_bytes, "replay_followups"),
    Some((2 * log_bytes).to_string()),
    "{step_file_read_bytes}"
  );

  let lines = lines.lock().unwrap();
  let [line] = lines.as_slice() else { panic!("one slow pass logs one line: {lines:?}") };
  let row = charliebot_core::logline::parse(line).expect("the line reads back");
  assert_eq!(row.event, "task_recovery_session_slow");
  assert_eq!(row.field("session_id"), Some(node.id.as_str()));
  let elapsed_ms: u64 = row.field("elapsed_ms").expect("the line has elapsed_ms").parse().unwrap();
  assert!(elapsed_ms >= SLOW_RECOVERY_STEP_MS, "{line}");
  let steps: Vec<&str> = row
    .field("step_ms")
    .expect("the line has step_ms")
    .split(' ')
    .map(|pair| {
      let (name, elapsed_ms) = pair.split_once('=').expect("a step is name=ms");
      elapsed_ms.parse::<u64>().expect("a step's ms is a number");
      name
    })
    .collect();
  assert_eq!(steps, ["load_meta", "replay_followups", "dispatch_pending"], "{line}");
  assert_eq!(row.field("file_reads"), Some("1"), "{line}");
  assert_eq!(row.field("file_read_bytes"), Some(log_bytes.to_string().as_str()), "{line}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_run_of_an_unknown_sequence_kind_lands_an_interrupted_finish() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let session_id = queue_sequence_run(features, "synthetic-kind", RunKind::Work).await;

  node_pass(&tasks, &session_id).await.expect("the node pass finishes");

  let events = features.store.load_all_facts(&session_id).expect("the session facts load");
  let outcome =
    run_records::terminal_outcome(&events, QUEUED_RUN_ID).expect("the terminal fact reads");
  assert_eq!(outcome, Some(RunOutcomeKind::Interrupted));
}

/// A queued run on a node whose newest `task_closed` fact repeats an earlier event id. The fold
/// skips a repeated id, so the node stays open, and the pass keeps the run unsettled. A read of the
/// newest lifecycle line alone would call the node closed and settle the run with a closed-task
/// stop.
#[tokio::test]
#[ignore = "integration"]
async fn the_closed_node_check_reads_the_task_state_of_the_full_fold() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let session_id = queue_sequence_run(features, "synthetic-kind", RunKind::Work).await;
  for event in [
    json!({"id": "synthetic-repeated-id", "type": "synthetic_note"}),
    json!({"id": "synthetic-repeated-id", "type": "task_closed", "outcome": "completed"}),
  ] {
    features.store.append_chat_event(&session_id, event).await.expect("the synthetic fact appends");
  }
  assert_eq!(features.store.task_state(&session_id).expect("the task state folds"), "open");

  node_pass(&tasks, &session_id).await.expect("the node pass finishes");

  let events = features.store.load_all_facts(&session_id).expect("the session facts load");
  assert!(
    !run_records::stop_requested_in_events(&events, QUEUED_RUN_ID, None),
    "the pass settled a queued run of an open node with a closed-task stop"
  );
}

/// A pid above Linux's `PID_MAX_LIMIT` (2^22 on 64-bit), so no process holds it and no stop signal
/// is ever sent.
const UNUSED_PID: u32 = (1 << 22) + 95;

/// A malformed `task_imported` fact fails the task fold. The Run facts still answer, so the pass
/// lands the durable stop of a dead launched run before the closed-node check returns the fold's
/// error.
#[tokio::test]
#[ignore = "integration"]
async fn a_rejected_task_fold_fails_the_pass_after_the_stop_requests_land() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let store = &features.store;
  let session_id = queue_sequence_run(features, "synthetic-kind", RunKind::Work).await;
  let launched_id = "synthetic-launched-run";
  let launched = RunRecord {
    session_id: session_id.clone(),
    pid: Some(UNUSED_PID),
    pid_start: Some("1".to_string()),
    ..run(launched_id, RunKind::Work, Some("2026-10-18T10:00:00Z"))
  };
  {
    let guard = store.control_lock().await;
    store
      .register_run_locked(&guard, &session_id, launched, None)
      .await
      .expect("the launched run registers");
    store
      .append_stop_request_locked(&guard, &session_id, launched_id, "synthetic-stop")
      .await
      .expect("the stop lands");
  }
  let import = json!({"id": "synthetic-import", "type": "task_imported", "pending_inputs": [{}]});
  store.append_chat_event(&session_id, import).await.expect("the malformed import fact appends");

  let error =
    node_pass(&tasks, &session_id).await.expect_err("the task fold rejects the import fact");

  assert!(
    format!("{error:#}").contains("without a stable input_id"),
    "the fold's error fails the pass: {error:#}"
  );
  let events = store.load_all_facts(&session_id).expect("the session facts load");
  let outcome =
    run_records::terminal_outcome(&events, launched_id).expect("the terminal fact reads");
  assert_eq!(
    outcome,
    Some(RunOutcomeKind::Interrupted),
    "the stop request landed before the pass failed"
  );
}

/// A boot on a home that did not launch a copied run leaves it as it is: no stop lands on the
/// launched run, and its session and run id are logged once however many passes meet it.
#[tokio::test]
async fn a_boot_on_another_home_leaves_a_copied_launched_run_untouched() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let store = &features.store;
  let session_id = queue_sequence_run(features, "synthetic-kind", RunKind::Work).await;
  let launched_id = "synthetic-copied-run";
  let launched = RunRecord {
    session_id: session_id.clone(),
    pid: Some(UNUSED_PID),
    pid_start: Some("1".to_string()),
    ..run(launched_id, RunKind::Work, Some("2026-10-18T10:00:00Z"))
  };
  {
    let guard = store.control_lock().await;
    store
      .register_run_locked(&guard, &session_id, launched, None)
      .await
      .expect("the launched run registers");
  }
  // Registration stamps this home; the copy keeps the home that launched the run.
  let other = tempfile::tempdir().expect("temporary directory exists");
  let mut stored = store
    .read_run_sync(&session_id, launched_id)
    .expect("the run reads")
    .expect("the launched run is recorded");
  stored.charliebot_home = Some(other.path().display().to_string());
  std::fs::write(
    store.run_metadata_path(&session_id, launched_id),
    run_records::run_record_text(&stored),
  )
  .expect("the copied record is written");
  {
    let guard = store.control_lock().await;
    store
      .append_stop_request_locked(&guard, &session_id, launched_id, "synthetic-stop")
      .await
      .expect("the stop lands");
  }
  let logs = LogCapture::default();
  let _capture = logs.install();

  node_pass(&tasks, &session_id).await.expect("the first pass runs");
  node_pass(&tasks, &session_id).await.expect("the second pass runs");

  let events = store.load_all_facts(&session_id).expect("the session facts load");
  let outcome =
    run_records::terminal_outcome(&events, launched_id).expect("the terminal fact reads");
  assert_eq!(outcome, None, "no outcome lands on a copied run");
  let text = logs.text();
  let skipped: Vec<&str> =
    text.lines().filter(|line| line.contains("task_recovery_foreign_run")).collect();
  assert_eq!(skipped.len(), 1, "the copied run is logged once: {text}");
  assert!(skipped[0].contains(launched_id) && skipped[0].contains(&session_id), "{text}");
}

/// Creates a closed implement worker node with `run_count` successful work runs. Each run carries
/// the repository path, so the replay of its follow-up reads the node's shared facts.
async fn closed_worker_node(
  features: &Arc<FeatureContext>,
  request_id: &str,
  run_count: usize,
) -> String {
  synthetic_node(features, request_id, TaskProfile::Worker, RunKind::Work, run_count, true).await
}

/// Creates a node of `profile` with `run_count` successful `kind` runs, closed only when `close` is
/// set. A worker node carries the implement task spec and the repository path its follow-up reads;
/// a manager node carries no task.
async fn synthetic_node(
  features: &Arc<FeatureContext>,
  request_id: &str,
  profile: TaskProfile,
  kind: RunKind,
  run_count: usize,
  close: bool,
) -> String {
  let worker = profile == TaskProfile::Worker;
  let task = features
    .store
    .create_task(
      CreateTask {
        request_id: request_id.to_string(),
        task_parent_id: None,
        profile,
        task: worker.then(|| TaskSpec {
          goal: "synthetic implementation".to_string(),
          repo_path: Some("/synthetic/repo".to_string()),
          task_type: Some(TaskType::Implement),
          ..TaskSpec::default()
        }),
        name: Some(request_id.to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("the synthetic worker node is created");
  let guard = features.store.control_lock().await;
  for index in 0..run_count {
    let run_id = format!("synthetic-run-{index:04}");
    let run = RunRecord {
      session_id: task.id.clone(),
      repo_path: worker.then(|| "/synthetic/repo".to_string()),
      ..run(&run_id, kind, None)
    };
    features
      .store
      .register_run_locked(&guard, &task.id, run, None)
      .await
      .expect("the synthetic run registers");
    features
      .store
      .record_finish_locked(&guard, &task.id, &run_id, RunOutcome::new(RunOutcomeKind::Success))
      .await
      .expect("the synthetic run finishes");
  }
  if close {
    features
      .store
      .append_control_fact(&guard, &task.id, json!({"type": "task_closed", "outcome": "completed"}))
      .await
      .expect("the synthetic node closes");
  }
  task.id
}

/// A re-attached turn's relay spawns the turn's next process, so the spawn callback records that
/// process on the run: the next restart re-attaches to the relay, not to the survivor the follow
/// replaced.
#[tokio::test]
async fn a_resumed_turn_spawn_records_the_relayed_process_on_the_run() -> anyhow::Result<()> {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let session_id = synthetic_node(
    features,
    "resume-spawn-node",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    0,
    false,
  )
  .await;
  let run_id = "resume-spawn-run";
  {
    let guard = features.store.control_lock().await;
    let record = RunRecord {
      session_id: session_id.clone(),
      ..run(run_id, RunKind::ManagerTurn, Some("2026-10-18T10:00:00Z"))
    };
    features.store.register_run_locked(&guard, &session_id, record, None).await?;
  }
  resume_spawn_callback(Arc::clone(features), session_id.clone(), run_id.to_string())(
    4242,
    Some("boot".to_string()),
  )
  .await?;

  let stored =
    features.store.read_run_sync(&session_id, run_id)?.context("the run record reads")?;
  assert_eq!((stored.pid, stored.pid_start.as_deref()), (Some(4242), Some("boot")));
  assert!(stored.started_at.is_some(), "the original start time stays");
  Ok(())
}

/// The store's history work for one node's recovery pass, measured from a cold snapshot of that
/// node.
async fn node_pass_history_work(
  features: &Arc<FeatureContext>,
  adapter: &TaskExecutionAdapter,
  session_id: &str,
) -> HistoryWork {
  features.store.evict_recovery_history(session_id);
  let before = features.store.history_work();
  reconcile_node(features, adapter, session_id, &mut PassCounters::default(), None)
    .await
    .expect("the node's pass finishes");
  let after = features.store.history_work();
  HistoryWork {
    file_reads: after.file_reads - before.file_reads,
    file_read_bytes: after.file_read_bytes - before.file_read_bytes,
    full_folds: after.full_folds - before.full_folds,
    folded_events: after.folded_events - before.folded_events,
    owned_event_clones: after.owned_event_clones - before.owned_event_clones,
    event_history_views: after.event_history_views - before.event_history_views,
    node_state_full_folds: after.node_state_full_folds - before.node_state_full_folds,
    node_state_folded_events: after.node_state_folded_events - before.node_state_folded_events,
    run_event_bytes_read: after.run_event_bytes_read - before.run_event_bytes_read,
    stored_events_parsed: after.stored_events_parsed - before.stored_events_parsed,
    checkpoint_parses: after.checkpoint_parses - before.checkpoint_parses,
  }
}

/// The history events before a checkpoint's suffix window, or zero when recovery made a full fold.
fn checkpoint_prefix_events(store: &Store, session_id: &str, full_folds: u64) -> u64 {
  if full_folds > 0 {
    return 0;
  }
  let path = charliebot_store::layout::fact_checkpoint_path(&store.session_dir(session_id));
  let bytes = std::fs::read(&path).expect("the suffix fold leaves its checkpoint");
  let header_end =
    bytes.iter().position(|byte| *byte == b'\n').expect("the checkpoint has a header line");
  let header: Value =
    serde_json::from_slice(&bytes[..header_end]).expect("the checkpoint header is JSON");
  let archived = store
    .read_metadata_fresh(session_id)
    .expect("the node metadata reads")
    .expect("the node metadata exists")
    .archive_offset
    .max(0) as u64;
  let covered = header["covered"].as_u64().expect("the checkpoint records its covered live prefix");
  archived + covered
}

#[tokio::test]
#[ignore = "integration"]
async fn recovery_history_reads_and_folds_do_not_grow_with_run_count() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let small_id = closed_worker_node(features, "synthetic-one-run-node", 1).await;
  let large_id = closed_worker_node(features, "synthetic-many-run-node", 8).await;
  let adapter = Arc::clone(&tasks.adapter);
  let small = node_pass_history_work(features, &adapter, &small_id).await;
  let large = node_pass_history_work(features, &adapter, &large_id).await;
  assert_eq!(
    small.file_reads, large.file_reads,
    "history reads grew with run count: one={small:?}, many={large:?}"
  );
  assert_eq!(
    small.full_folds, large.full_folds,
    "full folds grew with run count: one={small:?}, many={large:?}"
  );
  assert_eq!(small.owned_event_clones, 0, "one-run recovery copied event payloads: {small:?}");
  assert_eq!(large.owned_event_clones, 0, "many-run recovery copied event payloads: {large:?}");
  let small_events =
    features.store.load_all_facts(&small_id).expect("the one-run history loads").len();
  let large_events =
    features.store.load_all_facts(&large_id).expect("the many-run history loads").len();
  let small_prefix = checkpoint_prefix_events(&features.store, &small_id, small.full_folds);
  let large_prefix = checkpoint_prefix_events(&features.store, &large_id, large.full_folds);
  assert_eq!(
    small.folded_events + small_prefix,
    small_events as u64,
    "each event folds once across the checkpoint and the window"
  );
  assert_eq!(
    large.folded_events + large_prefix,
    large_events as u64,
    "each event folds once across the checkpoint and the window"
  );
}

#[tokio::test]
async fn a_file_up_to_the_mtime_slack_before_the_marker_keeps_its_node() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let session_id = closed_worker_node(features, "synthetic-slack-node", 0).await;
  let meta =
    features.store.load_meta(&session_id).await.expect("the meta loads").expect("the node exists");
  let session_dir = features.store.session_dir(&session_id);
  let marker = UtcDateTime::parse("2026-10-18T10:00:00Z").expect("the synthetic marker parses");
  let marker_time = SystemTime::from(marker.into_inner());
  for (before, expected) in
    [(Duration::from_millis(500), Some("file_after_marker")), (Duration::from_millis(1500), None)]
  {
    let stamp = marker_time - before;
    for path in
      [features.store.chat_events_path(&session_id), features.store.metadata_path(&session_id)]
    {
      std::fs::File::open(&path)
        .expect("the durable file exists")
        .set_modified(stamp)
        .expect("the mtime is set");
    }

    let boot_marker = BootMarker {
      pass_started_at: marker,
      failed_sessions: BTreeSet::new(),
      refused_sessions: BTreeSet::new(),
    };
    let source = SkipProofSource::read(
      &session_dir,
      SkipProofSource::metadata_file(&session_dir).expect("the metadata file stats"),
    )
    .expect("the session's log stats")
    .expect("both files exist");
    let reason = match boot_skip_check(features, &session_id, &meta, &boot_marker, Some(&source))
      .expect("the skip check reads")
    {
      SkipCheck::Keep(reason) => Some(reason),
      SkipCheck::Skip { .. } => None,
    };

    assert_eq!(reason, expected, "a durable file {before:?} before the marker");
  }
}

/// A turn that thinks for ten minutes after its input stores no event, so its node's log and
/// metadata stay as the input left them, before the boot marker. The turn's unended run keeps the
/// node, and once the run ends the same files skip: the verdict follows the run, not the log's
/// growth.
#[tokio::test]
async fn a_thinking_manager_turn_keeps_its_node_when_its_files_predate_the_marker() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let session_id = synthetic_node(
    features,
    "thinking-turn-node",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    0,
    true,
  )
  .await;
  let run_id = "thinking-turn-run";
  {
    let guard = features.store.control_lock().await;
    let record = RunRecord {
      session_id: session_id.clone(),
      ..run(run_id, RunKind::ManagerTurn, Some("2026-10-18T09:50:00Z"))
    };
    features
      .store
      .register_run_locked(&guard, &session_id, record, None)
      .await
      .expect("the turn's run registers");
  }
  let marker = BootMarker {
    pass_started_at: UtcDateTime::parse("2026-10-18T10:00:00Z")
      .expect("the synthetic marker parses"),
    failed_sessions: BTreeSet::new(),
    refused_sessions: BTreeSet::new(),
  };
  let stamp = SystemTime::from(
    UtcDateTime::parse("2026-10-18T09:50:00Z").expect("the stamp parses").into_inner(),
  );
  let session_dir = features.store.session_dir(&session_id);
  for path in
    [features.store.chat_events_path(&session_id), features.store.metadata_path(&session_id)]
  {
    std::fs::File::open(&path)
      .expect("the durable file exists")
      .set_modified(stamp)
      .expect("the mtime is set");
  }
  let meta =
    features.store.load_meta(&session_id).await.expect("the meta loads").expect("the node exists");
  let check = |source: SkipProofSource| {
    boot_skip_check(features, &session_id, &meta, &marker, Some(&source))
      .expect("the skip check reads")
  };
  let source = |session_dir: &std::path::Path| {
    SkipProofSource::read(
      session_dir,
      SkipProofSource::metadata_file(session_dir).expect("the metadata stats"),
    )
    .expect("the session's log stats")
    .expect("both files exist")
  };

  match check(source(&session_dir)) {
    SkipCheck::Keep(reason) => {
      assert_eq!(reason, "run_unended", "a turn still thinking keeps its node")
    }
    SkipCheck::Skip { .. } => panic!("a node whose turn is still running skips"),
  }

  {
    let guard = features.store.control_lock().await;
    features
      .store
      .record_finish_locked(&guard, &session_id, run_id, RunOutcome::new(RunOutcomeKind::Success))
      .await
      .expect("the turn finishes");
  }
  for path in
    [features.store.chat_events_path(&session_id), features.store.metadata_path(&session_id)]
  {
    std::fs::File::open(&path)
      .expect("the durable file exists")
      .set_modified(stamp)
      .expect("the mtime is set");
  }
  assert!(
    matches!(check(source(&session_dir)), SkipCheck::Skip { .. }),
    "the same quiet files skip once the run ends"
  );
}

/// The skip check's existence test is the metadata file's own stat, which also gives the proof its
/// metadata identity. A plain file where a session directory would be, and a directory without a
/// metadata file, are no node; a node whose log is absent is a node that keeps its pass, as it did
/// before.
#[tokio::test]
async fn the_skip_check_takes_existence_and_the_proof_identity_from_one_metadata_stat() {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let sessions = features.config.get().expect("the test config loads").sessions_dir();
  std::fs::create_dir_all(&sessions).expect("the sessions directory exists");
  let plain_file = sessions.join("not-a-session");
  std::fs::write(&plain_file, b"").expect("the plain file writes");
  assert!(
    matches!(
      examine_session_dir(features, &plain_file, None, &BootProof::default()),
      Ok(WalkEntry::Absent)
    ),
    "a plain file in the sessions directory is no node"
  );
  let empty = sessions.join("empty-session");
  std::fs::create_dir_all(&empty).expect("the empty directory exists");
  assert!(
    matches!(
      examine_session_dir(features, &empty, None, &BootProof::default()),
      Ok(WalkEntry::Absent)
    ),
    "a directory without a metadata file is no node"
  );
  let session_id = closed_worker_node(features, "synthetic-logless-node", 0).await;
  std::fs::remove_file(features.store.chat_events_path(&session_id)).expect("the log is removed");
  assert!(
    matches!(
      examine_session_dir(
        features,
        &features.store.session_dir(&session_id),
        None,
        &BootProof::default()
      ),
      Ok(WalkEntry::Kept { .. })
    ),
    "a node whose log is absent keeps its pass"
  );
}

/// A skip proof serves a node's verdict while the node's log and metadata keep the identities the
/// row recorded, with no tail read and no run-record read. The served verdict equals the one the
/// node's own files give. A node changed after the row was written, and a missing, stale or torn
/// proof, get the verdict from the node's own files.
#[tokio::test]
async fn a_skip_proof_serves_its_verdict_only_while_the_node_keeps_its_identities() {
  let (home, tasks) = startup_features().await;
  let features = &tasks.features;
  let session_id = closed_worker_node(features, "synthetic-proof-node", 1).await;
  let session_dir = features.store.session_dir(&session_id);
  let meta =
    features.store.load_meta(&session_id).await.expect("the meta loads").expect("the node exists");
  // The marker follows both files, so the node's own check reads no file as changed.
  let marker = BootMarker {
    pass_started_at: UtcDateTime::parse("2030-01-01T00:00:00Z")
      .expect("the synthetic marker parses"),
    failed_sessions: BTreeSet::new(),
    refused_sessions: BTreeSet::new(),
  };
  let source = SkipProofSource::read(
    &session_dir,
    SkipProofSource::metadata_file(&session_dir).expect("the metadata file stats"),
  )
  .expect("the session's log stats")
  .expect("both files exist");

  // The verdict the node's own files give, and what that check reads.
  let tails = features.store.task_state_tail_read_count();
  let runs = features.store.run_record_read_count();
  let own = match boot_skip_check(features, &session_id, &meta, &marker, Some(&source))
    .expect("the skip check reads")
  {
    SkipCheck::Keep(reason) => {
      panic!("a closed worker node with ended runs skips, not keeps {reason}")
    }
    SkipCheck::Skip { newest_backend } => newest_backend,
  };
  let own_tails = features.store.task_state_tail_read_count() - tails;
  let own_runs = features.store.run_record_read_count() - runs;

  // The same verdict from the proof, without either read.
  BootProof::write(
    home.path(),
    &[SkipProofRow { session_id: session_id.clone(), source, newest_backend: own.clone() }],
    &[],
  )
  .expect("the proof writes");
  let proof = BootProof::read(home.path());
  let tails = features.store.task_state_tail_read_count();
  let runs = features.store.run_record_read_count();
  match examine_session_dir(features, &session_dir, Some(&marker), &proof)
    .expect("the session is examined")
  {
    WalkEntry::Skipped { newest_backend, .. } => {
      assert_eq!(newest_backend, own, "the proof serves its own verdict")
    }
    _ => panic!("the proof skips the node"),
  }
  assert_eq!(
    features.store.task_state_tail_read_count(),
    tails,
    "the proof answers without a tail read"
  );
  assert_eq!(
    features.store.run_record_read_count(),
    runs,
    "the proof answers without a run-record read"
  );

  // A node whose log changed after the row was written runs its own check, and reaches the same
  // verdict.
  features
    .store
    .append_chat_event(&session_id, json!({"id": "late", "type": "assistant", "content": "x"}))
    .await
    .expect("the synthetic event appends");
  let tails = features.store.task_state_tail_read_count();
  match examine_session_dir(features, &session_dir, Some(&marker), &proof)
    .expect("the session is examined")
  {
    WalkEntry::Skipped { newest_backend, .. } => assert_eq!(newest_backend, own),
    _ => panic!("a changed node still skips on its own files"),
  }
  assert_eq!(
    features.store.task_state_tail_read_count(),
    tails,
    "a changed node scans only its appended bytes"
  );
  assert!(
    own_tails > 0 && own_runs > 0,
    "the reference check read the node's files: {own_tails} {own_runs}"
  );

  // A missing or torn proof serves nothing, so each node reads its own files.
  std::fs::remove_file(charliebot_core::home::boot_skip_proof_path(home.path()))
    .expect("the proof is removed");
  let missing = BootProof::read(home.path());
  match examine_session_dir(features, &session_dir, Some(&marker), &missing)
    .expect("the session is examined")
  {
    WalkEntry::Skipped { .. } => {}
    _ => panic!("a node without a proof keeps the walk's own verdict"),
  }
  std::fs::write(
    charliebot_core::home::boot_skip_proof_path(home.path()),
    b"{\"version\": 1}\nnode\t1\t2",
  )
  .expect("the torn proof writes");
  let torn = BootProof::read(home.path());
  assert!(torn.served(&session_id, &source).is_none(), "a torn row serves nothing");
  match examine_session_dir(features, &session_dir, Some(&marker), &torn)
    .expect("the session is examined")
  {
    WalkEntry::Skipped { .. } => {}
    _ => panic!("a torn proof leaves the walk's own verdict"),
  }
  // A proof whose row names the pre-change identities serves nothing either: the row is stale for
  // this node.
  BootProof::write(
    home.path(),
    &[SkipProofRow { session_id: session_id.clone(), source, newest_backend: own.clone() }],
    &[],
  )
  .expect("the stale proof writes");
  let stale = BootProof::read(home.path());
  let changed = SkipProofSource::read(
    &session_dir,
    SkipProofSource::metadata_file(&session_dir).expect("the metadata file stats"),
  )
  .expect("the session's log stats")
  .expect("both files exist");
  assert_eq!(stale.served(&session_id, &changed), None, "a row of other identities serves nothing");
  match examine_session_dir(features, &session_dir, Some(&marker), &stale)
    .expect("the session is examined")
  {
    WalkEntry::Skipped { .. } => {}
    _ => panic!("a stale proof leaves the walk's own verdict"),
  }
}

/// The boot walk defers a node with a pending input to its launch, which runs after the port. A
/// user message that arrives after the walk joins the queue, and the launch leaves each input
/// pending once: neither is lost or doubled.
#[tokio::test]
async fn a_deferred_launch_leaves_each_pending_input_once_when_a_message_arrives_first()
-> anyhow::Result<()> {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let node = synthetic_node(
    features,
    "deferred-launch-node",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    0,
    false,
  )
  .await;
  tasks
    .adapter
    .dispatch
    .admit_input(&node, charliebot_core::event_types::USER, "a follow-up", "user", json!({}))
    .await?;

  let crate::recovery::PassEnd::Launch(tail) =
    crate::recovery::walk_task_tree(features, &tasks.adapter).await?
  else {
    anyhow::bail!("the walk leaves the node's launch for the port");
  };
  assert_eq!(tail.launches.len(), 1, "the walk defers the one node with a pending input");
  assert_eq!(tasks.adapter.dispatch.pending_inputs(&node)?.len(), 1, "the walk admits no input");

  tasks
    .adapter
    .dispatch
    .admit_input(&node, charliebot_core::event_types::USER, "a second follow-up", "user", json!({}))
    .await?;
  let counters = crate::recovery::launch::run(&tasks.adapter, tail).await?;
  assert_eq!(counters.nodes, 1, "the launch ends the one node's pass");
  assert_eq!(tasks.adapter.dispatch.pending_inputs(&node)?.len(), 2, "each input is queued once");
  Ok(())
}

/// A boot pass that finds the task-tree index past its TTL serves the index it holds. The pass
/// rebuilds nothing, so the first build of the boot is the only one.
#[tokio::test]
async fn a_boot_pass_serves_an_aged_tree_index_without_rebuilding_it() -> anyhow::Result<()> {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let node = synthetic_node(
    features,
    "aged-index-node",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    0,
    false,
  )
  .await;
  node_pass(&tasks, &node).await?;
  assert_eq!(features.store.task_tree_index_build_count(), 1, "the first pass builds the index");

  features.store.expire_tree_index_for_test();
  let before = features.store.task_tree_index_build_count();
  reconcile_task_tree(features, &tasks.adapter).await?;
  assert_eq!(
    features.store.task_tree_index_build_count() - before,
    0,
    "a boot pass over an aged index serves it instead of rebuilding it"
  );
  Ok(())
}

/// Record launch requests. In the stop case, finish the batch before requesting shutdown so the
/// next boot has a durable claim to observe.
struct RecordingLaunches {
  features: Arc<FeatureContext>,
  stop_on_launch: bool,
  launched: std::sync::Mutex<Vec<String>>,
}

impl crate::dispatch::DispatchExecutor for RecordingLaunches {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [charliebot_store::ChatEvent],
    _launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, charliebot_store::StoreResult<Option<String>>> {
    Box::pin(async move {
      self.launched.lock().expect("the launch record is not poisoned").push(session_id.to_string());
      if self.stop_on_launch {
        let store = &self.features.store;
        let guard = store.control_lock().await;
        let record = RunRecord {
          session_id: session_id.to_string(),
          input_event_ids: pending_inputs
            .iter()
            .map(|event| event.get("id").unwrap().as_str().unwrap().to_string())
            .collect(),
          ..run("claimed", RunKind::ManagerTurn, None)
        };
        store.register_run_locked(&guard, session_id, record, None).await?;
        store
          .record_finish_locked(
            &guard,
            session_id,
            "claimed",
            RunOutcome::new(RunOutcomeKind::Success),
          )
          .await?;
        self.features.services.startup_stop.cancel();
        return Ok(Some("claimed".to_string()));
      }
      Ok(None)
    })
  }
}

/// Two nodes with a pending input each, walked to their deferred launches, with a recording
/// executor installed.
async fn deferred_launches_over_two_nodes(
  tasks: &Arc<TaskRuntime>,
  stop_on_launch: bool,
) -> anyhow::Result<(Vec<String>, Arc<RecordingLaunches>)> {
  let features = &tasks.features;
  let mut nodes = Vec::new();
  for request_id in ["deferred-launch-first", "deferred-launch-second"] {
    let node =
      synthetic_node(features, request_id, TaskProfile::Manager, RunKind::ManagerTurn, 0, false)
        .await;
    tasks
      .adapter
      .dispatch
      .admit_input(&node, charliebot_core::event_types::USER, "a follow-up", "user", json!({}))
      .await?;
    nodes.push(node);
  }
  let recorder = Arc::new(RecordingLaunches {
    features: Arc::clone(features),
    stop_on_launch,
    launched: Default::default(),
  });
  tasks.adapter.dispatch.set_executor(Some(recorder.clone()));
  Ok((nodes, recorder))
}

/// A stop request during the post-port launches ends them before the next node, and the pass writes
/// nothing: the marker stays unwritten and the lifecycle pass stays open, so the next boot repeats
/// the pass.
#[tokio::test]
async fn a_stop_during_the_launches_writes_no_marker_and_leaves_the_pass_open() -> anyhow::Result<()>
{
  let (home, tasks) = startup_features().await;
  let (nodes, recorder) = deferred_launches_over_two_nodes(&tasks, true).await?;
  let crate::recovery::PassEnd::Launch(tail) =
    crate::recovery::walk_task_tree(&tasks.features, &tasks.adapter).await?
  else {
    anyhow::bail!("the walk leaves both nodes' launches for the port");
  };
  assert_eq!(tail.launches.len(), 2, "the walk defers both nodes");
  assert!(tasks.features.store.boot_lifecycle_pass_open(), "the walk opens the lifecycle pass");

  crate::recovery::launch::run(&tasks.adapter, tail).await?;

  let launched = recorder.launched.lock().expect("the launch record is not poisoned").clone();
  assert_eq!(launched, vec![nodes[0].clone()], "the stop ends the launches before the second node");
  assert!(read_boot_recovery_marker(home.path())?.is_none(), "a stopped pass writes no marker");
  assert!(
    tasks.features.store.boot_lifecycle_pass_open(),
    "a stopped pass leaves its lifecycle pass open"
  );
  Ok(())
}

#[tokio::test]
async fn the_last_input_precedes_history_and_stays_claimed_across_a_stopped_pass()
-> anyhow::Result<()> {
  let (home, tasks) = startup_features().await;
  let features = &tasks.features;
  // One history node is enough: the sort below puts it ahead of the waiting node, so only the
  // launch order keeps its replay behind the launch.
  closed_worker_node(features, "history", 1).await;
  let last =
    synthetic_node(features, "waiting", TaskProfile::Manager, RunKind::ManagerTurn, 0, false).await;
  tasks
    .adapter
    .dispatch
    .admit_input(&last, charliebot_core::event_types::USER, "waiting", "user", json!({}))
    .await?;
  let recorder = Arc::new(RecordingLaunches {
    features: Arc::clone(features),
    stop_on_launch: true,
    launched: Default::default(),
  });
  tasks.adapter.dispatch.set_executor(Some(recorder.clone()));
  let PassEnd::Launch(mut tail) = walk_task_tree(features, &tasks.adapter).await? else {
    anyhow::bail!("expected deferred launches");
  };
  tail.launches.sort_by_key(|node| node.session_id == last);
  assert_eq!(tail.launches.len(), 2);
  let stopped = launch::run(&tasks.adapter, tail).await?;
  assert_eq!(stopped.followups, 0);
  assert!(read_boot_recovery_marker(home.path())?.is_none());

  let mut hooks = RuntimeHooks::new();
  crate::test_support::empty_memory::register(&mut hooks)?;
  let fresh = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
  let boot = crate::test_support::task_runtime_over(fresh);
  boot.adapter.dispatch.set_executor(Some(recorder.clone()));
  let completed = reconcile_task_tree(&boot.features, &boot.adapter).await?;
  assert_eq!(completed.followups, 2);
  assert!(read_boot_recovery_marker(home.path())?.is_some());
  assert_eq!(*recorder.launched.lock().unwrap(), vec![last]);
  Ok(())
}

/// The executor stops the pass at the waiting node. Any earlier history replay would already
/// count, and a drain left in node order would never reach the manager behind it.
#[tokio::test]
#[ignore = "integration"]
async fn drains_and_held_runs_reach_the_waiting_batch_before_history() -> anyhow::Result<()> {
  use crate::test_support::recovery_support::{Stack, synthetic_run};

  let stack = Stack::start_with_cron_controller("exit 0").await?;
  stack.write_access_key()?;
  stack.dispatch.set_executor(None);
  for index in 0..8 {
    closed_worker_node(&stack.features, &format!("history-{index}"), 4).await;
  }
  let waiting = stack.node("waiting", None, TaskProfile::Manager, None).await?;
  stack
    .dispatch
    .admit_input(&waiting.id, charliebot_core::event_types::USER, "waiting", "user", json!({}))
    .await?;
  stack
    .register(RunRecord {
      sequence_ref: Some(SequenceRef {
        kind: "cron".into(),
        owner_ref: "owner".into(),
        position: 0,
      }),
      held_since: Some(UtcDateTime::now()),
      ..synthetic_run(&waiting.id, "held", RunKind::Work)
    })
    .await?;
  let manager = stack.node("manager", None, TaskProfile::Manager, None).await?;
  stack.queue_run(&manager.id, "dead", RunKind::ManagerTurn).await?;
  stack.launch(&manager.id, "dead", UNUSED_PID, "1-424000").await?;
  let recorder = Arc::new(RecordingLaunches {
    features: Arc::clone(&stack.features),
    stop_on_launch: true,
    launched: Default::default(),
  });
  stack.dispatch.set_executor(Some(recorder.clone()));
  let PassEnd::Launch(mut tail) = walk_task_tree(&stack.features, &stack.adapter).await? else {
    anyhow::bail!("expected deferred launches");
  };
  tail.launches.sort_by_key(|node| (node.session_id == manager.id, node.session_id == waiting.id));
  let stopped = launch::run(&stack.adapter, tail).await?;
  assert_eq!(stopped.drained, 1);
  assert_eq!(stopped.followups, 1, "only the waiting node's sequence controller ran");
  assert_eq!(*recorder.launched.lock().unwrap(), vec![waiting.id.clone()]);
  assert!(stack.adapter.held_runs().contains(&(waiting.id, "held".into())));
  stack.wait_terminal(&manager.id, "dead").await?;
  Ok(())
}

/// The control for the stop test: without a stop, the same launches reach every node, and the pass
/// writes its marker and closes its lifecycle pass.
#[tokio::test]
async fn a_completed_launch_writes_the_marker_and_closes_the_pass() -> anyhow::Result<()> {
  let (home, tasks) = startup_features().await;
  let (nodes, recorder) = deferred_launches_over_two_nodes(&tasks, false).await?;
  let crate::recovery::PassEnd::Launch(tail) =
    crate::recovery::walk_task_tree(&tasks.features, &tasks.adapter).await?
  else {
    anyhow::bail!("the walk leaves both nodes' launches for the port");
  };

  crate::recovery::launch::run(&tasks.adapter, tail).await?;

  let launched = recorder.launched.lock().expect("the launch record is not poisoned").clone();
  assert_eq!(launched, nodes, "each deferred node is launched once, in walk order");
  assert!(read_boot_recovery_marker(home.path())?.is_some(), "a completed pass writes its marker");
  assert!(
    !tasks.features.store.boot_lifecycle_pass_open(),
    "a completed pass closes its lifecycle pass"
  );
  Ok(())
}

/// The child reports the parent holds for `child_id`.
fn child_reports_of(
  features: &Arc<FeatureContext>,
  parent_id: &str,
  child_id: &str,
) -> anyhow::Result<usize> {
  Ok(
    features
      .store
      .load_all_facts_view_sync(parent_id)?
      .iter()
      .filter(|event| {
        event.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
          == Some(charliebot_core::event_types::CHILD_REPORT)
          && event.get("child_session_id").and_then(charliebot_store::compact::CompactValue::as_str)
            == Some(child_id)
      })
      .count(),
  )
}

/// A live run that ends before the post-port launches reports its close once and launches its input
/// no second time. The walk defers the worker for its pending input; the run then takes that input
/// and finishes live, which closes the worker and reports it to the parent. The launches replay the
/// finished run, and add neither a report nor a launch.
#[tokio::test]
async fn a_live_run_that_ends_before_the_launches_reports_once_and_launches_no_second_time()
-> anyhow::Result<()> {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let parent = synthetic_node(
    features,
    "live-end-parent",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    0,
    false,
  )
  .await;
  let child =
    synthetic_worker_child(features, &parent, "live-end-child", TaskType::QuickEdit).await;
  let input = tasks
    .adapter
    .dispatch
    .admit_input(&child, charliebot_core::event_types::USER, "a follow-up", "user", json!({}))
    .await?;
  let input_id = input
    .get("id")
    .and_then(charliebot_store::compact::CompactValue::as_str)
    .expect("the admitted input has an id")
    .to_string();
  let recorder = Arc::new(RecordingLaunches {
    features: Arc::clone(features),
    stop_on_launch: false,
    launched: Default::default(),
  });
  tasks.adapter.dispatch.set_executor(Some(recorder.clone()));

  let crate::recovery::PassEnd::Launch(tail) =
    crate::recovery::walk_task_tree(features, &tasks.adapter).await?
  else {
    anyhow::bail!("the walk leaves the worker's launch for the port");
  };
  assert_eq!(
    tail.launches.iter().filter(|launch| launch.session_id == child).count(),
    1,
    "the walk defers the worker"
  );

  let run_id = "live-ending-run";
  {
    let guard = features.store.control_lock().await;
    let record = RunRecord {
      session_id: child.clone(),
      repo_path: Some("/synthetic/repo".to_string()),
      ..run(run_id, RunKind::Work, None)
    };
    features.store.register_run_locked(&guard, &child, record, None).await?;
  }
  let outcome =
    RunOutcome { input_event_ids: vec![input_id], ..RunOutcome::new(RunOutcomeKind::Success) };
  tasks.adapter.dispatch.finish_run(&child, run_id, outcome).await?;
  assert_eq!(
    child_reports_of(features, &parent, &child)?,
    1,
    "the live finish reports the worker once"
  );

  crate::recovery::launch::run(&tasks.adapter, tail).await?;

  assert_eq!(
    child_reports_of(features, &parent, &child)?,
    1,
    "the replay after the port adds no second report"
  );
  let launched = recorder.launched.lock().expect("the launch record is not poisoned").clone();
  assert!(
    !launched.contains(&child),
    "the run took the input, so the launches launch nothing for the worker"
  );
  Ok(())
}

/// Remove the `run_finished` facts of `run_id` from the session's chat log and drop the folded
/// caches: the state a rolled-back sync leaves, the record's end fields standing without their fact.
fn strip_run_finished_facts(features: &Arc<FeatureContext>, session_id: &str, run_id: &str) {
  let path = features.store.chat_events_path(session_id);
  let text = std::fs::read_to_string(&path).expect("the chat log reads");
  let kept = text
    .lines()
    .filter(|line| {
      let Ok(event) = serde_json::from_str::<Value>(line) else { return true };
      !(event.get("type").and_then(Value::as_str)
        == Some(charliebot_core::event_types::RUN_FINISHED)
        && event.get(charliebot_core::event_types::RUN_ID).and_then(Value::as_str) == Some(run_id))
    })
    .collect::<Vec<_>>()
    .join("\n");
  std::fs::write(&path, format!("{kept}\n")).expect("the stripped chat log writes");
  features.store.evict_recovery_history(session_id);
}

/// A run whose record kept `ended_at` while its `run_finished` fact was lost — the state a rolled-back
/// sync or a power loss leaves — has its finish recorded again by the replay: the fact is restored,
/// the follow-up delivers once, and a second pass adds nothing.
#[tokio::test]
async fn a_replay_restores_a_finish_whose_fact_was_lost() -> anyhow::Result<()> {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let adapter = Arc::clone(&tasks.adapter);
  let parent = synthetic_node(
    features,
    "lost-finish-parent",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    0,
    false,
  )
  .await;
  let child =
    synthetic_worker_child(features, &parent, "lost-finish-child", TaskType::QuickEdit).await;
  let run_id = "lost-finish-run";
  {
    let guard = features.store.control_lock().await;
    let record = RunRecord {
      session_id: child.clone(),
      repo_path: Some("/synthetic/repo".to_string()),
      ..run(run_id, RunKind::Work, Some("2026-10-18T10:00:00Z"))
    };
    features.store.register_run_locked(&guard, &child, record, None).await?;
    features
      .store
      .record_finish_locked(
        &guard,
        &child,
        run_id,
        RunOutcome { exit_code: Some(0), ..RunOutcome::new(RunOutcomeKind::Success) },
      )
      .await?;
    guard.release().await?;
  }
  strip_run_finished_facts(features, &child, run_id);
  assert_eq!(
    features.store.node_state(&child)?.runs.terminal_outcome(run_id)?,
    None,
    "the fact is gone"
  );
  let ended_at =
    features.store.read_run_sync(&child, run_id)?.expect("the run record reads").ended_at;
  assert!(ended_at.is_some(), "the record kept its end fields");
  let records = features.store.list_run_records_sync(&child)?;

  let mut counters = PassCounters::default();
  replay_followups_with_records(features, &adapter, &child, &mut counters, &records, None, None)
    .await?;
  assert_eq!(counters.followups, 1, "the restored finish is followed up");
  assert_eq!(
    features.store.node_state(&child)?.runs.terminal_outcome(run_id)?,
    Some(RunOutcomeKind::Success),
    "the fact is restored"
  );
  assert_eq!(child_reports_of(features, &parent, &child)?, 1, "the follow-up delivers once");
  assert_eq!(
    features.store.read_run_sync(&child, run_id)?.expect("the run record reads").ended_at,
    ended_at,
    "the record's end time stays"
  );

  let mut again = PassCounters::default();
  replay_followups_with_records(features, &adapter, &child, &mut again, &records, None, None)
    .await?;
  assert_eq!(child_reports_of(features, &parent, &child)?, 1, "no second delivery");
  Ok(())
}

/// A manager turn whose `master_done` fact was lost keeps its event in the run directory: the replay
/// writes the same event back, once, so the turn's boundary and receipts read as they did.
#[tokio::test]
async fn a_replay_restores_a_lost_master_done() -> anyhow::Result<()> {
  let (_home, tasks) = startup_features().await;
  let features = &tasks.features;
  let adapter = Arc::clone(&tasks.adapter);
  let session_id = synthetic_node(
    features,
    "lost-done-node",
    TaskProfile::Manager,
    RunKind::ManagerTurn,
    0,
    false,
  )
  .await;
  let run_id = "lost-done-run";
  {
    let guard = features.store.control_lock().await;
    let record =
      RunRecord { session_id: session_id.clone(), ..run(run_id, RunKind::ManagerTurn, None) };
    features.store.register_run_locked(&guard, &session_id, record, None).await?;
    features
      .store
      .record_finish_locked(&guard, &session_id, run_id, RunOutcome::new(RunOutcomeKind::Success))
      .await?;
    guard.release().await?;
  }
  let done = json!({
    "type": charliebot_core::event_types::MASTER_DONE,
    "exit_code": 0,
    "still_thinking": false,
    charliebot_core::event_types::RUN_ID: run_id,
  });
  let done_path =
    features.store.run_dir(&session_id, run_id).join(crate::prompts::DONE_EVENT_FILENAME);
  std::fs::write(&done_path, serde_json::to_string(&done)?)?;
  let records = features.store.list_run_records_sync(&session_id)?;

  let mut counters = PassCounters::default();
  replay_followups_with_records(
    features,
    &adapter,
    &session_id,
    &mut counters,
    &records,
    None,
    None,
  )
  .await?;
  let facts = features.store.run_turn_facts_sync(
    &session_id,
    run_id,
    &[charliebot_core::event_types::MASTER_DONE],
  )?;
  assert_eq!(facts.len(), 1, "the kept event is written back");
  let restored = facts[0].to_value();
  assert_eq!(restored.get("exit_code").and_then(Value::as_i64), Some(0));
  assert_eq!(restored.get("still_thinking").and_then(Value::as_bool), Some(false));

  let mut again = PassCounters::default();
  replay_followups_with_records(features, &adapter, &session_id, &mut again, &records, None, None)
    .await?;
  let facts = features.store.run_turn_facts_sync(
    &session_id,
    run_id,
    &[charliebot_core::event_types::MASTER_DONE],
  )?;
  assert_eq!(facts.len(), 1, "a second pass writes nothing more");
  Ok(())
}

#[tokio::test]
async fn a_failed_skip_check_fails_only_its_own_session() -> anyhow::Result<()> {
  let (home, tasks) = startup_features().await;
  let features = &tasks.features;
  let broken =
    synthetic_node(features, "a-broken", TaskProfile::Manager, RunKind::ManagerTurn, 0, false)
      .await;
  let healthy =
    synthetic_node(features, "b-healthy", TaskProfile::Manager, RunKind::ManagerTurn, 0, false)
      .await;
  std::fs::write(features.store.session_dir(&broken).join("metadata.json"), "not json")?;
  features.store.invalidate_cache(&broken);

  let counters = reconcile_task_tree(features, &tasks.adapter).await?;

  assert_eq!((counters.nodes, counters.full), (2, 1), "{healthy} takes its pass");
  let marker = read_boot_recovery_marker(home.path())?.expect("the pass completes");
  assert_eq!(marker.failed_sessions, BTreeSet::from([broken]));
  Ok(())
}
