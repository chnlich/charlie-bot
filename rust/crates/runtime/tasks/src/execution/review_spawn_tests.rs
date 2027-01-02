//! The moved-head review (`review_spawn.rs`): each branch that starts a review or refuses to, and the one retry of a
//! moved head's review that ended without a verdict. The launches are held at the start (`let_go_launches`), so a
//! registered review stays queued and no backend runs.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events;
use charliebot_store::layout;
use charliebot_store::metadata::{SessionMetadata, TaskSpec, TaskType};
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunKind, RunRecord};
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus, write_trigger};
use serde_json::json;
use tempfile::TempDir;

use super::UtcDateTime;
use crate::land::review_rebase::{ReviewCheck, check_review_head};
use crate::land::{
  LandingRecord, MAX_FIX_ROUNDS, STATE_APPROVED_NOT_LANDED, STATE_REVIEW_NEEDED, TaskLanding,
  read_landing_record, write_landing_record,
};
use crate::landing_caller::ReviewStart;
use crate::later_run::EndSource;
use crate::prompts::PromptSnapshot;
use crate::task_runtime::TaskRuntime;
use crate::test_fixtures;
use crate::work_commits::first_review_run_id;

use super::TaskExecutionAdapter;

const WORK_RUN: &str = "run-work";

/// The closing words of the head's review in the incident: the reason and the questions it leaves open.
const HEAD_VERDICT: &str =
  "BLOCKED: the disk floor refuses the repro. Question: may the floor be lowered?";
/// The closing words of a later review of the same head, a short follow-up.
const FOLLOW_UP: &str = "BLOCKED again: the disk floor still refuses.";

struct Fixture {
  _home: TempDir,
  tasks: Arc<TaskRuntime>,
  /// The task that the work session reports to.
  parent_id: String,
  meta: SessionMetadata,
  work: RunRecord,
}

impl Fixture {
  fn adapter(&self) -> Arc<TaskExecutionAdapter> {
    Arc::clone(&self.tasks.adapter)
  }

  /// The child reports that the work's session sent its parent, in order.
  fn child_reports(&self) -> Vec<ChatEvent> {
    self
      .tasks
      .features
      .store
      .load_all_facts(&self.parent_id)
      .expect("the parent's facts read")
      .into_iter()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::CHILD_REPORT)
          && event.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str)
            == Some(self.meta.id.as_str())
      })
      .collect()
  }

  /// Records a quota failure of the work's backend, so that no backend is left to review the work run.
  fn exhaust_work_backend(&self) {
    let cfg = self.tasks.features.config.get().expect("the config loads");
    self
      .tasks
      .pool
      .record_member_failure(
        &cfg,
        "fable",
        event_types::QUOTA_REASON_QUOTA_ERROR,
        "synthetic quota error",
        None,
      )
      .expect("the quota failure records");
  }

  fn session_dir(&self) -> PathBuf {
    self.tasks.features.store.session_dir(&self.meta.id)
  }

  /// The summaries of the child reports that the parent holds for the work session, in order.
  fn report_summaries(&self) -> Vec<String> {
    self
      .tasks
      .features
      .store
      .load_all_facts_view_sync(&self.parent_id)
      .unwrap()
      .iter()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::CHILD_REPORT)
          && event.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str)
            == Some(self.meta.id.as_str())
      })
      .map(|event| {
        event.get("summary").and_then(CompactValue::as_str).unwrap_or_default().to_string()
      })
      .collect()
  }

  /// Records `run_id` as ended with `outcome`, its closing words `verdict` in its events log.
  async fn finish_review(&self, run_id: &str, outcome: &str, verdict: &str) {
    let run_dir = self.tasks.features.store.run_dir(&self.meta.id, run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
      run_dir.join(RUN_EVENTS_NAME),
      format!("{}\n", json!({"type": "result", "result": verdict})),
    )
    .unwrap();
    self.record_outcome(run_id, outcome).await;
  }

  /// Records `run_id` as ended with `outcome`, with no closing words in its events log.
  async fn record_outcome(&self, run_id: &str, outcome: &str) {
    self
      .tasks
      .features
      .store
      .append_chat_event(
        &self.meta.id,
        json!({"type":"run_finished","run_id":run_id,"outcome":outcome}),
      )
      .await
      .unwrap();
  }

  /// Leaves one pending trigger in the work session, as a review that schedules a wake does.
  fn park_trigger(&self) {
    let trigger = PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id: "trigger-review-wake".to_string(),
      session_id: self.meta.id.clone(),
      fire_at: UtcDateTime::parse("2026-12-17T20:00:00Z").unwrap(),
      message: "wake".to_string(),
      created_at: UtcDateTime::parse("2026-12-17T19:50:00Z").unwrap(),
      status: TriggerStatus::Pending,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
    };
    write_trigger(&self.session_dir(), &trigger).unwrap();
  }

  /// The pending trigger fires: its files leave the session.
  fn fire_trigger(&self) {
    std::fs::remove_dir_all(layout::triggers_dir(&self.session_dir())).unwrap();
  }

  /// The run that a trigger wake starts on the work session: the continuation of the latest run, as dispatch builds it.
  /// Dispatch claims the input that woke the run, so the run carries that input.
  async fn wake_run(&self, run_id: &str) -> RunRecord {
    let mut wake = super::worker_run_record(&self.meta.id, run_id, "", None);
    wake.input_event_ids = vec![format!("claimed-input-{run_id}")];
    self.adapter().inherit_worker_continuation(&self.meta, &mut wake).await.unwrap();
    wake
  }

  async fn register(&self, run: RunRecord) {
    let store = &self.tasks.features.store;
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &self.meta.id, run, None).await.unwrap();
  }

  fn review_id(&self, attempt: usize) -> String {
    control_events::stable_run_id(&self.meta.id, &format!("review:{WORK_RUN}:{attempt}"))
  }

  /// The reviews of the work run that read `sha` as their start, in the order the store lists them.
  fn reviews_reading(&self, sha: &str) -> Vec<RunRecord> {
    self
      .tasks
      .features
      .store
      .list_run_records_sync(&self.meta.id)
      .unwrap()
      .into_iter()
      .filter(|run| {
        run.kind == RunKind::Review
          && run.review_of_run_id.as_deref() == Some(WORK_RUN)
          && run.review_start_sha.as_deref() == Some(sha)
      })
      .collect()
  }

  /// Every review of the work run, whatever it reads.
  fn reviews(&self) -> Vec<RunRecord> {
    self
      .tasks
      .features
      .store
      .list_run_records_sync(&self.meta.id)
      .unwrap()
      .into_iter()
      .filter(|run| {
        run.kind == RunKind::Review && run.review_of_run_id.as_deref() == Some(WORK_RUN)
      })
      .collect()
  }

  /// Writes the landing record of the task, in state `state` on head `sha`.
  fn write_landing(&self, state: &str, sha: &str) {
    let record = LandingRecord {
      approved_sha: None,
      state: state.to_string(),
      repo: "synthetic/synthetic".to_string(),
      base: "main".to_string(),
      sha: sha.to_string(),
      pr_url: None,
      checks: Vec::new(),
      head_pushed_at: None,
      pushed_at: None,
      rebase_retries: 0,
      queue_ref: None,
      base_before: None,
      fix_rounds: 0,
      conflict_rounds: 0,
      prior_write: None,
      new_failures: None,
      screenshot_check: None,
      error: None,
    };
    write_landing_record(&self.session_dir(), &record).unwrap();
  }

  /// The record of a review of the work run, with id `run_id`, on `backend`, started on `start`.
  fn review_record(&self, run_id: &str, backend: &str, start: Option<&str>) -> RunRecord {
    // The run listing sorts by start time, and a wake continues the last run in it: each registration starts a minute
    // after the one before it, as the runs of a session do.
    let registered = self.tasks.features.store.list_run_records_sync(&self.meta.id).unwrap().len();
    RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some(WORK_RUN.to_string()),
      repo_path: self.work.repo_path.clone(),
      review_start_sha: start.map(str::to_string),
      started_at: Some(UtcDateTime::parse(&format!("2026-12-17T11:{registered:02}:00Z")).unwrap()),
      ..super::worker_run_record(&self.meta.id, run_id, backend, None)
    }
  }

  /// Registers a review of the work run with id `run_id`, started on `start`, and records its outcome when `outcome`
  /// is given.
  async fn register_review(
    &self,
    run_id: &str,
    backend: &str,
    start: Option<&str>,
    outcome: Option<&str>,
  ) -> RunRecord {
    self.register_run_finished(self.review_record(run_id, backend, start), outcome).await
  }

  /// Registers `run`, and records its finish with `outcome` when one is given.
  async fn register_run_finished(&self, run: RunRecord, outcome: Option<&str>) -> RunRecord {
    let store = &self.tasks.features.store;
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &self.meta.id, run.clone(), None).await.unwrap();
    drop(guard);
    if let Some(outcome) = outcome {
      store
        .append_chat_event(
          &self.meta.id,
          json!({"type":"run_finished","run_id":run.id,"outcome":outcome}),
        )
        .await
        .unwrap();
    }
    run
  }
}

/// A task whose work run ran on the `fable` option and succeeded. The Claude login is set, so `fable` is a selectable
/// reviewer, and the launches are held.
async fn fixture(request_id: &str) -> Fixture {
  fixture_with_login(request_id, true).await
}

/// The fixture over a Claude login when `with_login` is set. Without one the backends are not account-backed, so a
/// quota failure of one of them is recorded on the pool.
async fn fixture_with_login(request_id: &str, with_login: bool) -> Fixture {
  fixture_over(request_id, with_login, "/synthetic/repo", None).await
}

/// The fixture whose work run records `repo_path` and, when given, `worktree`.
async fn fixture_over(
  request_id: &str,
  with_login: bool,
  repo_path: &str,
  worktree: Option<&str>,
) -> Fixture {
  let home = tempfile::tempdir().expect("temporary directory is available");
  let login = home.path().join("login");
  test_fixtures::write_login(&login);
  let config_login = with_login.then_some(login.as_path());
  let tasks = test_fixtures::claude_tasks(
    &home.path().join("home"),
    &test_fixtures::claude_config(config_login),
  );
  tasks.adapter.let_go_launches().await.expect("the launches are held");
  assert!(
    tasks.features.services.startup_stop.mark_ready(),
    "the server is ready, so a landing is not deferred"
  );
  let parent = test_fixtures::manager_session(
    &tasks.features,
    &format!("{request_id}-parent"),
    "fable",
    None,
    "claude-review-parent",
  )
  .await;
  let meta = test_fixtures::child_manager_session(
    &tasks.features,
    &parent.id,
    request_id,
    "claude-review-spawn",
  )
  .await;
  let work = RunRecord {
    kind: RunKind::Work,
    repo_path: Some(repo_path.to_string()),
    worktree_path: worktree.map(str::to_string),
    base_branch: Some("main".to_string()),
    branch_name: Some("task".to_string()),
    started_at: Some(UtcDateTime::parse("2026-12-17T10:00:00Z").unwrap()),
    ..super::worker_run_record(&meta.id, WORK_RUN, "fable", None)
  };
  let store = &tasks.features.store;
  let guard = store.control_lock().await;
  store.register_run_locked(&guard, &meta.id, work.clone(), None).await.unwrap();
  drop(guard);
  store
    .append_chat_event(
      &meta.id,
      json!({"type":"run_finished","run_id":WORK_RUN,"outcome":"success"}),
    )
    .await
    .unwrap();
  Fixture { _home: home, tasks, parent_id: parent.id, meta, work }
}

fn moved_head() -> String {
  "b".repeat(40)
}

fn first_start() -> String {
  "a".repeat(40)
}

/// A review of the moved head that its own attempt registered, recorded with `outcome`.
async fn moved_review(
  fixture: &Fixture,
  attempt: usize,
  backend: &str,
  outcome: &str,
) -> RunRecord {
  let head = moved_head();
  fixture.register_review(&fixture.review_id(attempt), backend, Some(&head), Some(outcome)).await
}

/// The first review of the work run, which started on the work's own base and ran on `backend`.
async fn first_review(fixture: &Fixture, backend: &str) -> RunRecord {
  let first_id = first_review_run_id(&fixture.meta.id, WORK_RUN);
  fixture.register_review(&first_id, backend, Some(&first_start()), Some("success")).await
}

#[tokio::test]
async fn a_task_with_no_landing_record_starts_no_moved_head_review() {
  let fixture = fixture("moved-head-no-record").await;
  let run = first_review(&fixture, "reviewer-a").await;
  let started = fixture
    .adapter()
    .spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run, EndSource::Observed)
    .await
    .unwrap();
  assert!(!started, "no record, no follow-up");
  assert_eq!(fixture.reviews().len(), 1, "only the first review is registered");
}

#[tokio::test]
async fn a_landing_record_that_is_not_review_needed_starts_no_moved_head_review() {
  let fixture = fixture("moved-head-other-state").await;
  fixture.write_landing("ci-failed", &moved_head());
  let run = first_review(&fixture, "reviewer-a").await;
  let started = fixture
    .adapter()
    .spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run, EndSource::Observed)
    .await
    .unwrap();
  assert!(!started, "a record that is not review-needed starts nothing");
  assert_eq!(fixture.reviews().len(), 1, "only the first review is registered");
}

#[tokio::test]
async fn a_review_that_already_reads_the_moved_head_starts_no_second_one() {
  let fixture = fixture("moved-head-own-start").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let run = moved_review(&fixture, 2, "reviewer-b", "success").await;
  let started = fixture
    .adapter()
    .spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run, EndSource::Observed)
    .await
    .unwrap();
  assert!(started, "the run's end is the head's last end: it reports and ends the follow-up");
  assert_eq!(fixture.reviews().len(), 1, "no review is added");
  assert_eq!(
    fixture.report_summaries().len(),
    1,
    "the head's review ended without landing: one report"
  );
}

#[tokio::test]
async fn a_replayed_follow_up_finds_the_review_it_queued_and_queues_none() {
  let fixture = fixture("moved-head-replay").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let run = first_review(&fixture, "reviewer-a").await;
  moved_review(&fixture, 2, "reviewer-b", "success").await;
  let started = fixture
    .adapter()
    .spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run, EndSource::Observed)
    .await
    .unwrap();
  assert!(started, "the follow-up ends here: its review already exists");
  assert_eq!(fixture.reviews().len(), 2, "the replay adds no review");
  assert_eq!(
    fixture.report_summaries().len(),
    1,
    "the head's review ended without landing: the parent gets one report"
  );
}

#[tokio::test]
async fn a_moved_head_with_a_selectable_reviewer_queues_one_review_that_starts_at_the_head() {
  let fixture = fixture("moved-head-spawn").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let run = first_review(&fixture, "reviewer-a").await;
  let started = fixture
    .adapter()
    .spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run, EndSource::Observed)
    .await
    .unwrap();
  assert!(started, "the review is queued and the follow-up ends here");
  let queued = fixture.reviews_reading(&moved_head());
  assert_eq!(queued.len(), 1, "one review reads the moved head");
  assert_eq!(queued[0].id, fixture.review_id(2), "the review takes the next attempt number");
  assert_eq!(queued[0].backend.as_deref(), Some("fable"), "the selected reviewer is recorded");
}

#[tokio::test]
async fn a_moved_head_with_no_selectable_reviewer_reports_blocked_and_queues_none() {
  let fixture = fixture("moved-head-no-reviewer").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  // The work ran on `fable`, and the one review so far also tried `fable`: no other backend is left to select.
  let run = first_review(&fixture, "fable").await;
  let started = fixture
    .adapter()
    .spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run, EndSource::Observed)
    .await
    .unwrap();
  assert!(started, "a blocked report ends the follow-up");
  assert!(
    fixture.reviews_reading(&moved_head()).is_empty(),
    "no review of the moved head is queued"
  );
}

#[tokio::test]
async fn a_moved_head_review_that_fails_is_started_once_more() {
  let fixture = fixture("moved-head-failed").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  let failed = moved_review(&fixture, 2, "reviewer-b", "failed").await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &failed,
      "failed",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();
  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    2,
    "the failed review is started once more"
  );
}

#[tokio::test]
async fn a_moved_head_review_that_is_interrupted_is_started_once_more() {
  let fixture = fixture("moved-head-interrupted").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  let stopped = moved_review(&fixture, 2, "reviewer-b", "interrupted").await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &stopped,
      "interrupted",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();
  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    2,
    "the stopped review is started once more"
  );
}

#[tokio::test]
async fn a_moved_head_review_that_fails_with_no_other_reviewer_is_not_retried() {
  let fixture = fixture("moved-head-retry-no-reviewer").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  // The work ran on `fable`, and the first review and the moved review tried both backends: none is left to select.
  first_review(&fixture, "fable").await;
  let failed = moved_review(&fixture, 2, "reviewer-b", "failed").await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &failed,
      "failed",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();
  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    1,
    "no retry of the moved head is queued"
  );
}

#[tokio::test]
async fn a_moved_head_review_whose_retry_also_fails_is_not_started_a_third_time() {
  let fixture = fixture("moved-head-retry-failed").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  moved_review(&fixture, 2, "reviewer-b", "failed").await;
  let retry = moved_review(&fixture, 3, "reviewer-b", "failed").await;
  fixture
    .adapter()
    .after_review_run(&fixture.meta, &retry, "failed", None, Vec::new(), false, EndSource::Observed)
    .await
    .unwrap();
  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    2,
    "the retry is the last attempt of the moved head"
  );
}

#[tokio::test]
async fn a_first_review_that_fails_is_retried_at_the_first_review_start() {
  // The first review's own retry keeps the start that the first attempt recorded, not the moved head.
  let fixture = fixture("first-review-failed").await;
  let failed = first_review_run_failed(&fixture).await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &failed,
      "failed",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();
  let retries = fixture.reviews_reading(&first_start());
  assert_eq!(retries.len(), 2, "the first review and its retry both start at the first start");
  assert!(
    retries.iter().any(|run| run.id == fixture.review_id(2)),
    "the retry takes the next attempt number"
  );
}

/// The first review of the work run, recorded as failed.
async fn first_review_run_failed(fixture: &Fixture) -> RunRecord {
  let first_id = first_review_run_id(&fixture.meta.id, WORK_RUN);
  fixture.register_review(&first_id, "reviewer-a", Some(&first_start()), Some("failed")).await
}

#[tokio::test]
async fn a_recovered_failed_review_starts_no_follow_up_while_a_later_run_is_queued() {
  let fixture = fixture("review-recovered-later-queued").await;
  let failed = first_review_run_failed(&fixture).await;
  let store = &fixture.tasks.features.store;
  let guard = store.control_lock().await;
  let later = RunRecord {
    started_at: None,
    ..super::worker_run_record(&fixture.meta.id, "run-later", "fable", None)
  };
  store.register_run_locked(&guard, &fixture.meta.id, later, None).await.unwrap();
  drop(guard);
  fixture
    .adapter()
    .after_worker_run_inner(&fixture.meta, &failed, "failed", None, EndSource::Recovered)
    .await
    .unwrap();
  assert_eq!(
    fixture.reviews_reading(&first_start()).len(),
    1,
    "a failed review that a start settles starts no retry while the queued later run waits"
  );
}

#[tokio::test]
async fn a_head_review_held_by_a_trigger_is_reported_once_when_its_wake_ends() {
  // The incident's order: the first review queues the head's review, which ends blocked while a trigger is pending, so
  // its report is held. The wake that the trigger starts then ends with the head already reviewed.
  let fixture = fixture("moved-head-trigger-wake").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  // The head's review that the first review queues (`a_moved_head_with_a_selectable_reviewer_queues_one_review_...`
  // checks the queueing). It is registered with a start time, as a launched run has one: the wake continues the last
  // run of the listing, which orders by start time.
  let head_review =
    fixture.register_review(&fixture.review_id(2), "reviewer-b", Some(&moved_head()), None).await;
  fixture.finish_review(&head_review.id, "success", HEAD_VERDICT).await;
  fixture.park_trigger();
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &head_review,
      "success",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();
  assert!(fixture.report_summaries().is_empty(), "the pending trigger holds the report");

  fixture.fire_trigger();
  let wake = fixture.wake_run("run-wake").await;
  fixture.register(wake.clone()).await;
  fixture.finish_review(&wake.id, "success", FOLLOW_UP).await;
  fixture
    .adapter()
    .after_review_run(&fixture.meta, &wake, "success", None, Vec::new(), false, EndSource::Observed)
    .await
    .unwrap();

  let reports = fixture.report_summaries();
  assert_eq!(reports.len(), 1, "the wake's end sends the one report");
  assert!(
    reports[0].contains(HEAD_VERDICT),
    "the report carries the head review's verdict: {}",
    reports[0]
  );
  assert!(
    reports[0].contains(FOLLOW_UP),
    "the report carries the wake's follow-up too: {}",
    reports[0]
  );
  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    2,
    "the wake continues the head's review and queues none"
  );
}

#[tokio::test]
async fn a_trigger_wake_after_the_head_moved_reads_the_head_review_it_continues() {
  let fixture = fixture("moved-head-wake-start").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  moved_review(&fixture, 2, "reviewer-b", "success").await;
  let wake = fixture.wake_run("run-wake").await;
  assert_eq!(
    wake.review_start_sha.as_deref(),
    Some(moved_head().as_str()),
    "the wake reviews the current head, not the first start"
  );
  assert_eq!(
    fixture.adapter().queued_moved_head(&fixture.meta.id, &wake).unwrap(),
    None,
    "the wake continues the head review's conversation: it is not a fresh queued review"
  );
}

#[tokio::test]
async fn a_moved_head_review_queued_after_the_old_review_wakes_reads_the_head_when_retried() {
  // The incident's order: the landing names the head `review-needed`, and the old review's trigger wake runs at the old
  // review's start. The wake does not stand in for the head's review: its end queues that review, which reads the head
  // and keeps it when it is retried.
  let fixture = fixture("moved-head-order").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let old = first_review(&fixture, "reviewer-a").await;
  fixture.park_trigger();
  fixture
    .adapter()
    .after_review_run(&fixture.meta, &old, "success", None, Vec::new(), false, EndSource::Observed)
    .await
    .unwrap();
  assert!(
    fixture.reviews_reading(&moved_head()).is_empty(),
    "the pending trigger holds the follow-up: no review yet"
  );

  fixture.fire_trigger();
  let wake = fixture.wake_run("run-old-wake").await;
  assert_eq!(
    wake.review_start_sha.as_deref(),
    Some(first_start().as_str()),
    "the wake continues the old review at its own start"
  );
  fixture.register(wake.clone()).await;
  fixture.finish_review(&wake.id, "success", FOLLOW_UP).await;
  fixture
    .adapter()
    .after_review_run(&fixture.meta, &wake, "success", None, Vec::new(), false, EndSource::Observed)
    .await
    .unwrap();

  let queued = fixture.reviews_reading(&moved_head());
  assert_eq!(queued.len(), 1, "the wake's end queues exactly one review of the moved head");
  assert!(
    queued[0].input_event_ids.is_empty(),
    "the queued review claims no input and starts fresh"
  );

  let cfg = fixture.tasks.features.config.get().unwrap();
  let retry = crate::task_sessions::create_retry(
    &fixture.tasks.features.store,
    &cfg,
    &fixture.meta.id,
    "retry-of-queued-review",
    &queued[0].id,
    None,
    None,
  )
  .await
  .unwrap();
  assert_eq!(
    retry.review_start_sha.as_deref(),
    Some(moved_head().as_str()),
    "a retry of the queued review reads the moved head, not the first attempt's start"
  );
}

#[tokio::test]
async fn a_review_of_the_current_head_that_ends_blocked_reports_its_verdict_once() {
  let fixture = fixture("moved-head-blocked-report").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let first = first_review(&fixture, "reviewer-a").await;
  let head_review =
    fixture.register_review(&fixture.review_id(2), "reviewer-b", Some(&moved_head()), None).await;
  fixture.finish_review(&head_review.id, "success", HEAD_VERDICT).await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &head_review,
      "success",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();

  let reports = fixture.report_summaries();
  assert_eq!(reports.len(), 1, "the head's review that ended blocked is reported");
  assert!(
    reports[0].contains(HEAD_VERDICT),
    "the report quotes the head's verdict: {}",
    reports[0]
  );
  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    1,
    "no review is queued again for the head"
  );

  fixture
    .adapter()
    .spawn_moved_head_review(&fixture.meta.id, &fixture.work, &first, EndSource::Observed)
    .await
    .unwrap();
  assert_eq!(
    fixture.report_summaries().len(),
    1,
    "a replayed end of the first review sends no second report"
  );
}

#[tokio::test]
async fn a_review_queued_for_a_moved_head_sends_no_report() {
  let fixture = fixture("moved-head-queued-quiet").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let first = first_review(&fixture, "reviewer-a").await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &first,
      "success",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();
  assert_eq!(fixture.reviews_reading(&moved_head()).len(), 1, "the head's review is queued");
  assert!(
    fixture.report_summaries().is_empty(),
    "a queued review ends the follow-up without a report"
  );
}

/// A backend option that runs `backend`, as a reviewer's launch reads it.
fn option(backend: &str) -> BackendOption {
  BackendOption {
    id: backend.to_string(),
    label: backend.to_string(),
    model: "claude-review".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "cc-claude".to_string(),
    type_fields: Default::default(),
    visible: true,
    manager_turns_only: false,
  }
}

/// Whether a run that `backend` launches inherits an earlier run's conversation, as its launch reads the continuation.
fn continues_earlier_run(fixture: &Fixture, run: &RunRecord, backend: &str) -> bool {
  let facts = fixture.tasks.features.store.node_state(&fixture.meta.id).unwrap();
  fixture
    .adapter()
    .run_continuation(
      &fixture.meta,
      run,
      &option(backend),
      &PromptSnapshot::default(),
      &facts,
      &facts.runs,
    )
    .unwrap()
    .is_some()
}

#[tokio::test]
async fn a_review_the_server_spawns_inherits_no_earlier_review_conversation() {
  let fixture = fixture("spawned-review-fresh").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  // The head's review ended with no verdict, and the server spawns its retry on another backend. The retry is not the
  // head's first review, so the finished head review's conversation and handoff must not reach it either.
  moved_review(&fixture, 2, "reviewer-b", "success").await;
  let retry =
    fixture.register_review(&fixture.review_id(3), "reviewer-a", Some(&moved_head()), None).await;
  assert!(
    !continues_earlier_run(&fixture, &retry, "reviewer-a"),
    "a spawned review starts fresh: an earlier review's conversation, handoff and landing record are not its own"
  );
}

#[tokio::test]
async fn a_trigger_wake_of_a_review_keeps_the_conversation_it_follows() {
  let fixture = fixture("wake-keeps-conversation").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  // The review it follows left a native conversation under the same backend, model and prompt, so the wake resumes it.
  let snapshot = tempfile::tempdir().expect("temporary directory is available");
  let snapshot_path = snapshot.path().join("prompt_snapshot.json");
  let hash = PromptSnapshot::default().prompt_hash();
  std::fs::write(&snapshot_path, json!({"prompt_hash": hash}).to_string()).unwrap();
  let mut followed =
    fixture.review_record(&fixture.review_id(2), "reviewer-b", Some(&moved_head()));
  followed.native_session_id = Some("native-review-2".to_string());
  followed.model = Some("claude-review".to_string());
  followed.prompt_snapshot_ref = Some(snapshot_path.to_string_lossy().into_owned());
  fixture.register_run_finished(followed, Some("success")).await;
  let wake = fixture.wake_run("run-wake").await;
  assert!(
    continues_earlier_run(&fixture, &wake, "reviewer-b"),
    "a wake that dispatch claims resumes the native conversation of the review it follows"
  );
}

#[tokio::test]
async fn an_outside_stop_continuation_of_a_review_resumes_the_review_it_continues() {
  let fixture = fixture("outside-stop-review-resumes").await;
  // The review that an outside signal stopped left a native conversation under the same backend, model and prompt.
  let snapshot = tempfile::tempdir().expect("temporary directory is available");
  let snapshot_path = snapshot.path().join("prompt_snapshot.json");
  let hash = PromptSnapshot::default().prompt_hash();
  std::fs::write(&snapshot_path, json!({"prompt_hash": hash}).to_string()).unwrap();
  let stopped_id = first_review_run_id(&fixture.meta.id, WORK_RUN);
  let mut stopped = fixture.review_record(&stopped_id, "reviewer-a", Some(&first_start()));
  stopped.native_session_id = Some("native-review-stopped".to_string());
  stopped.model = Some("claude-review".to_string());
  stopped.prompt_snapshot_ref = Some(snapshot_path.to_string_lossy().into_owned());
  fixture.register_run_finished(stopped, Some("interrupted")).await;
  let continuation_id =
    TaskExecutionAdapter::outside_stop_continuation_id(&fixture.meta.id, &stopped_id);
  let mut continuation =
    fixture.review_record(&continuation_id, "reviewer-a", Some(&first_start()));
  continuation.retry_of_run_id = Some(stopped_id);
  assert!(
    continues_earlier_run(&fixture, &continuation, "reviewer-a"),
    "an outside stop's continuation of a review resumes its own conversation, which a spawned review does not"
  );
}

#[tokio::test]
async fn a_trigger_wake_on_another_backend_takes_no_earlier_review_handoff() {
  let fixture = fixture("wake-other-backend-fresh").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  moved_review(&fixture, 2, "reviewer-b", "success").await;
  let wake = fixture.wake_run("run-wake").await;
  assert!(
    !continues_earlier_run(&fixture, &wake, "reviewer-a"),
    "a wake that cannot resume the review it follows starts fresh: that review's handoff is not its own context"
  );
}

#[tokio::test]
async fn a_moved_head_review_that_ends_with_no_verdict_is_started_once_more() {
  let fixture = fixture("moved-head-silent").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  // The head's review ends with no closing words, and the landing still names the head as review-needed.
  let silent = moved_review(&fixture, 2, "reviewer-b", "success").await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &silent,
      "success",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();

  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    2,
    "the silent review is started once more"
  );
  let retry =
    fixture.reviews_reading(&moved_head()).into_iter().find(|run| run.id == fixture.review_id(3));
  let retry = retry.expect("the retry takes the next attempt number");
  assert_eq!(
    fixture.adapter().queued_moved_head(&fixture.meta.id, &retry).unwrap(),
    Some(moved_head()),
    "the retry's prompt names the head: the landing record there belongs to the earlier review"
  );
  assert!(
    fixture.report_summaries().is_empty(),
    "the retry is queued, so the parent gets no report yet"
  );
}

#[tokio::test]
async fn a_moved_head_retry_that_also_ends_with_no_verdict_is_reported_once() {
  let fixture = fixture("moved-head-silent-twice").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  let silent = moved_review(&fixture, 2, "reviewer-b", "success").await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &silent,
      "success",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();
  let retry =
    fixture.reviews_reading(&moved_head()).into_iter().find(|run| run.id == fixture.review_id(3));
  let retry = retry.expect("the retry is queued");

  fixture.record_outcome(&retry.id, "success").await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &retry,
      "success",
      None,
      Vec::new(),
      false,
      EndSource::Observed,
    )
    .await
    .unwrap();

  assert_eq!(
    fixture.reviews_reading(&moved_head()).len(),
    2,
    "no third review of the head is queued"
  );
  let reports = fixture.report_summaries();
  assert_eq!(reports.len(), 1, "the head's two silent reviews end in one report");
  for id in [fixture.review_id(2), fixture.review_id(3)] {
    assert!(reports[0].contains(&id), "the report names review {id}: {}", reports[0]);
  }
}

#[tokio::test]
async fn a_moved_head_that_landed_gets_no_retry_of_its_silent_review() {
  let fixture = fixture("moved-head-landed-no-retry").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  let silent = moved_review(&fixture, 2, "reviewer-b", "success").await;
  // The head's checks failed after the review ended, so the record no longer names the head as review-needed.
  fixture.write_landing("ci-failed", &moved_head());
  let retried = fixture
    .adapter()
    .retry_moved_head_review(&fixture.meta.id, &fixture.work, &silent)
    .await
    .unwrap();
  assert!(!retried, "a record that is no longer review-needed starts no retry");
  assert_eq!(fixture.reviews_reading(&moved_head()).len(), 1, "no review is queued");
}

#[tokio::test]
async fn a_recovered_success_with_no_reviewer_reports_blocked_once() {
  let fixture = fixture_with_login("no-reviewer-recovered", false).await;
  fixture.exhaust_work_backend();
  fixture
    .adapter()
    .after_worker_run_inner(&fixture.meta, &fixture.work, "success", None, EndSource::Recovered)
    .await
    .unwrap();
  let reports = fixture.child_reports();
  assert_eq!(reports.len(), 1, "the blocked report goes out when no later run of the task waits");
  assert_eq!(reports[0].get("outcome").and_then(CompactValue::as_str), Some("blocked"));
}

#[tokio::test]
async fn a_recovered_success_with_no_reviewer_holds_its_report_while_a_later_run_waits() {
  let fixture = fixture_with_login("no-reviewer-later-queued", false).await;
  fixture.exhaust_work_backend();
  let store = &fixture.tasks.features.store;
  let guard = store.control_lock().await;
  let later = RunRecord {
    started_at: None,
    ..super::worker_run_record(&fixture.meta.id, "run-later", "fable", None)
  };
  store.register_run_locked(&guard, &fixture.meta.id, later, None).await.unwrap();
  drop(guard);
  fixture
    .adapter()
    .after_worker_run_inner(&fixture.meta, &fixture.work, "success", None, EndSource::Recovered)
    .await
    .unwrap();
  assert!(
    fixture.child_reports().is_empty(),
    "the no-reviewer report waits for the queued later run's own end"
  );
}

#[tokio::test]
async fn a_recovered_success_with_no_reviewer_is_not_held_by_a_later_failed_run() {
  let fixture = fixture_with_login("no-reviewer-later-failed", false).await;
  fixture.exhaust_work_backend();
  let later = RunRecord {
    started_at: Some(UtcDateTime::parse("2026-12-17T11:00:00Z").unwrap()),
    ..super::worker_run_record(&fixture.meta.id, "run-later-failed", "fable", None)
  };
  fixture.register_run_finished(later, Some("failed")).await;
  fixture
    .adapter()
    .after_worker_run_inner(&fixture.meta, &fixture.work, "success", None, EndSource::Recovered)
    .await
    .unwrap();
  let reports = fixture.child_reports();
  assert_eq!(
    reports.len(),
    1,
    "a later failed run, already ended, does not hold the success's blocked report"
  );
  assert_eq!(reports[0].get("outcome").and_then(CompactValue::as_str), Some("blocked"));
}

#[tokio::test]
async fn a_recovered_interrupted_review_reports_once_when_no_later_run_waits() {
  let fixture = fixture("interrupted-review-recovered").await;
  let stopped = fixture
    .register_review(&fixture.review_id(2), "reviewer-a", Some(&first_start()), Some("interrupted"))
    .await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &stopped,
      "interrupted",
      None,
      Vec::new(),
      false,
      EndSource::Recovered,
    )
    .await
    .unwrap();
  let reports = fixture.child_reports();
  assert_eq!(
    reports.len(),
    1,
    "the interrupted review's report goes out when no later run of the task waits"
  );
  assert_eq!(reports[0].get("outcome").and_then(CompactValue::as_str), Some("interrupted"));
}

/// A failed review whose sibling review already succeeded: the sibling's success carries the outcome only for a replay.
async fn failed_review_beside_a_succeeded_sibling(fixture: &Fixture, replaying: bool) {
  first_review(fixture, "reviewer-a").await;
  let failed = fixture
    .register_review(&fixture.review_id(2), "reviewer-b", Some(&first_start()), Some("failed"))
    .await;
  fixture
    .adapter()
    .after_review_run(
      &fixture.meta,
      &failed,
      "failed",
      None,
      Vec::new(),
      replaying,
      EndSource::Recovered,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_launch_refused_failed_review_with_a_succeeded_sibling_still_reports() {
  let fixture = fixture("launch-refused-review-sibling").await;
  failed_review_beside_a_succeeded_sibling(&fixture, false).await;
  let reports = fixture.child_reports();
  assert_eq!(reports.len(), 1, "a launch-refused review with no later run reports its failure");
  assert_eq!(reports[0].get("outcome").and_then(CompactValue::as_str), Some("failed"));
}

#[tokio::test]
async fn a_replayed_failed_review_with_a_succeeded_sibling_sends_nothing() {
  let fixture = fixture("replayed-review-sibling").await;
  failed_review_beside_a_succeeded_sibling(&fixture, true).await;
  assert!(
    fixture.child_reports().is_empty(),
    "the sibling's success carries the replayed failure's outcome"
  );
}

/// A repository whose `origin` holds `main`, with the branch `task` one commit past it in its own worktree.
struct Repo {
  root: TempDir,
}

impl Repo {
  fn create() -> Self {
    let repo = Repo { root: tempfile::tempdir().unwrap() };
    git(repo.root.path(), &["init", "-q", "-b", "main", "repo"]);
    for (key, value) in [("user.name", "synthetic"), ("user.email", "synthetic@example.invalid")] {
      git(&repo.path(), &["config", key, value]);
    }
    commit_file(&repo.path(), "base.txt", "base");
    git(repo.root.path(), &["clone", "-q", "--bare", "repo", "origin.git"]);
    let origin = format!("file://{}", repo.root.path().join("origin.git").display());
    git(&repo.path(), &["remote", "add", "origin", &origin]);
    git(&repo.path(), &["fetch", "-q", "origin"]);
    let worktree = repo.worktree().display().to_string();
    git(&repo.path(), &["worktree", "add", "-q", "-b", "task", &worktree]);
    commit_file(&repo.worktree(), "work.txt", "work");
    repo
  }

  fn path(&self) -> PathBuf {
    self.root.path().join("repo")
  }

  fn worktree(&self) -> PathBuf {
    self.root.path().join("worktree")
  }

  fn head(&self) -> String {
    git(&self.worktree(), &["rev-parse", "HEAD"])
  }

  async fn fixture(&self, request_id: &str) -> Fixture {
    let (path, worktree) = (self.path(), self.worktree());
    fixture_over(request_id, true, path.to_str().unwrap(), worktree.to_str()).await
  }
}

fn git(cwd: &Path, args: &[&str]) -> String {
  let output = Command::new("git").arg("-C").arg(cwd).args(args).output().unwrap();
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn commit_file(cwd: &Path, name: &str, text: &str) {
  std::fs::write(cwd.join(name), text).unwrap();
  git(cwd, &["add", name]);
  git(cwd, &["commit", "-q", "-m", text]);
}

/// Ends review `run`, which changed the branch as the caller did before this call, with a blocked verdict and no
/// landing call, and runs its follow-up.
async fn end_blocked_review(fixture: &Fixture, meta: &SessionMetadata, run: &RunRecord) {
  fixture.finish_review(&run.id, "success", HEAD_VERDICT).await;
  fixture
    .adapter()
    .after_review_run(meta, run, "success", None, Vec::new(), false, EndSource::Observed)
    .await
    .unwrap();
}

/// The fixture's session as a task whose spec declares branch delivery.
fn branch_delivery_meta(fixture: &Fixture, repo: &Repo) -> SessionMetadata {
  let mut meta = fixture.meta.clone();
  meta.task = Some(TaskSpec {
    goal: "## Goal\nsynthetic\n\n## Delivery\n- branch\n".to_string(),
    repo_path: Some(repo.path().display().to_string()),
    task_type: Some(TaskType::Implement),
    ..TaskSpec::default()
  });
  meta
}

fn landing(fixture: &Fixture) -> Option<LandingRecord> {
  read_landing_record(&fixture.session_dir()).unwrap()
}

/// The landing record names `head` as unreviewed, the parent holds no report, and one new review reads `head` on a
/// backend other than the one of `run`.
fn assert_head_queued(fixture: &Fixture, run: &RunRecord, head: &str) {
  let record = landing(fixture).expect("the end of the review writes a record");
  assert_eq!((record.state.as_str(), record.sha.as_str()), (STATE_REVIEW_NEEDED, head));
  let error = record.error.unwrap();
  let start = run.review_start_sha.as_deref().unwrap();
  assert!(error.contains(head) && error.contains(start), "both commits are named: {error}");
  assert!(fixture.report_summaries().is_empty(), "no blocked report");
  let queued = fixture.reviews_reading(head);
  assert_eq!(queued.len(), 1, "one review reads the new head");
  assert_ne!(queued[0].backend, run.backend);
}

/// The first review of the work run, started on `start` and still running.
async fn running_first_review(fixture: &Fixture, start: &str) -> RunRecord {
  let first_id = first_review_run_id(&fixture.meta.id, WORK_RUN);
  fixture.register_review(&first_id, "reviewer-a", Some(start), None).await
}

#[tokio::test]
#[ignore = "integration"]
async fn a_branch_delivery_review_that_moves_the_head_and_ends_blocked_queues_a_review() {
  let repo = Repo::create();
  let fixture = repo.fixture("left-head-branch").await;
  let run = running_first_review(&fixture, &repo.head()).await;
  commit_file(&repo.worktree(), "fix.txt", "fix");

  end_blocked_review(&fixture, &branch_delivery_meta(&fixture, &repo), &run).await;

  assert_head_queued(&fixture, &run, &repo.head());
}

#[tokio::test]
#[ignore = "integration"]
async fn a_landing_review_that_adds_or_rewrites_a_commit_and_ends_blocked_queues_a_review() {
  for (request_id, rewrite) in [("left-head-added", false), ("left-head-amended", true)] {
    let repo = Repo::create();
    let fixture = repo.fixture(request_id).await;
    let run = running_first_review(&fixture, &repo.head()).await;
    if rewrite {
      std::fs::write(repo.worktree().join("work.txt"), "amended").unwrap();
      git(&repo.worktree(), &["commit", "-q", "-a", "--amend", "--no-edit"]);
    } else {
      commit_file(&repo.worktree(), "fix.txt", "fix");
    }

    end_blocked_review(&fixture, &fixture.meta, &run).await;

    assert_head_queued(&fixture, &run, &repo.head());
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn an_earlier_approval_neither_delivers_nor_lands_the_head_a_review_moved() {
  let repo = Repo::create();
  let fixture = repo.fixture("left-head-approved").await;
  let approved = repo.head();
  fixture.write_landing(STATE_APPROVED_NOT_LANDED, &approved);
  let mut record = landing(&fixture).unwrap();
  record.approved_sha = Some(approved.clone());
  write_landing_record(&fixture.session_dir(), &record).unwrap();
  let run = running_first_review(&fixture, &approved).await;
  commit_file(&repo.worktree(), "fix.txt", "fix");
  let head = repo.head();

  end_blocked_review(&fixture, &branch_delivery_meta(&fixture, &repo), &run).await;

  assert_head_queued(&fixture, &run, &head);
  let mut work = fixture.work.clone();
  work.worktree_path = Some(repo.worktree().display().to_string());
  let (delivered, reason) =
    crate::branch_delivery::approved_branch(&work, &fixture.session_dir()).await.unwrap();
  assert!(delivered.is_none(), "{reason}");
  let ctx = TaskLanding::for_work(&work, &fixture.session_dir(), &SessionCgroupConfig::disabled())
    .await
    .unwrap();
  let old = ReviewStart { run_id: run.id.clone(), sha: approved };
  let prev = landing(&fixture);
  let check =
    check_review_head(&ctx, "main", Some(&old), &head, prev.as_ref(), "origin/main").await.unwrap();
  assert!(matches!(check, ReviewCheck::Moved(_)), "the old review cannot land the head: {check:?}");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_review_that_leaves_its_change_as_it_was_and_ends_blocked_is_reported() {
  for (request_id, rebase) in [("left-head-same", false), ("left-head-rebased", true)] {
    let repo = Repo::create();
    let fixture = repo.fixture(request_id).await;
    let run = running_first_review(&fixture, &repo.head()).await;
    if rebase {
      commit_file(&repo.path(), "other.txt", "other");
      git(&repo.root.path().join("origin.git"), &["fetch", "-q", "../repo", "main:main"]);
      git(&repo.path(), &["fetch", "-q", "origin"]);
      git(&repo.worktree(), &["rebase", "-q", "origin/main"]);
      assert_ne!(Some(repo.head()), run.review_start_sha);
    }

    end_blocked_review(&fixture, &fixture.meta, &run).await;

    assert_eq!(landing(&fixture), None);
    assert_eq!(fixture.report_summaries().len(), 1);
    assert_eq!(fixture.reviews().len(), 1);
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn a_queued_review_that_moves_the_head_again_queues_the_next_until_the_fix_rounds_end() {
  for (request_id, fix_rounds) in [("left-head-chain", 1), ("left-head-capped", MAX_FIX_ROUNDS)] {
    let repo = Repo::create();
    let fixture = repo.fixture(request_id).await;
    running_first_review(&fixture, &repo.head()).await;
    commit_file(&repo.worktree(), "fix.txt", "fix");
    let second_head = repo.head();
    fixture.write_landing(STATE_REVIEW_NEEDED, &second_head);
    let mut record = landing(&fixture).unwrap();
    record.fix_rounds = fix_rounds;
    write_landing_record(&fixture.session_dir(), &record).unwrap();
    let first_id = first_review_run_id(&fixture.meta.id, WORK_RUN);
    fixture.record_outcome(&first_id, "success").await;
    let run =
      fixture.register_review(&fixture.review_id(2), "reviewer-b", Some(&second_head), None).await;
    commit_file(&repo.worktree(), "again.txt", "again");

    end_blocked_review(&fixture, &fixture.meta, &run).await;

    if fix_rounds < MAX_FIX_ROUNDS {
      assert_head_queued(&fixture, &run, &repo.head());
    } else {
      assert_eq!(landing(&fixture), Some(record), "no record past the last round");
      assert_eq!(fixture.report_summaries().len(), 1);
      assert!(fixture.reviews_reading(&repo.head()).is_empty());
    }
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn an_unapproved_head_left_by_review_gets_a_review_even_after_an_error() {
  for outcome in ["failed", "interrupted", "success"] {
    let repo = Repo::create();
    let fixture = repo.fixture(outcome).await;
    let run = running_first_review(&fixture, &repo.head()).await;
    commit_file(&repo.worktree(), "fix.txt", "fix");
    if outcome == "success" {
      fixture.write_landing(crate::land::STATE_LANDING_ERROR, &repo.head());
    }
    fixture.finish_review(&run.id, outcome, HEAD_VERDICT).await;
    fixture
      .adapter()
      .after_review_run(&fixture.meta, &run, outcome, None, Vec::new(), false, EndSource::Observed)
      .await
      .unwrap();
    assert_head_queued(&fixture, &run, &repo.head());
  }
}
