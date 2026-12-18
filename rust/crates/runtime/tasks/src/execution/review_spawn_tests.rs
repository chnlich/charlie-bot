//! The moved-head review (`review_spawn.rs`): each branch that starts a review or refuses to, and the one retry of a
//! moved head's review that ended without a verdict. The launches are held at the start (`let_go_launches`), so a
//! registered review stays queued and no backend runs.

use std::sync::Arc;

use charliebot_store::control_events;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RunKind, RunRecord};
use serde_json::json;

use super::UtcDateTime;
use crate::land::{LandingRecord, STATE_FINAL_REVIEW_NEEDED, STATE_REVIEW_NEEDED, write_landing_record};
use crate::later_run::EndSource;
use crate::test_fixtures;
use crate::work_commits::first_review_run_id;

use super::TaskExecutionAdapter;

const WORK_RUN: &str = "run-work";

struct Fixture {
  _home: tempfile::TempDir,
  tasks: Arc<crate::task_runtime::TaskRuntime>,
  meta: SessionMetadata,
  work: RunRecord,
}

impl Fixture {
  fn adapter(&self) -> Arc<TaskExecutionAdapter> {
    Arc::clone(&self.tasks.adapter)
  }

  fn session_dir(&self) -> std::path::PathBuf {
    self.tasks.features.store.session_dir(&self.meta.id)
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
      .filter(|run| run.kind == RunKind::Review && run.review_of_run_id.as_deref() == Some(WORK_RUN))
      .collect()
  }

  /// Writes the landing record of the task, in state `state` on head `sha`.
  fn write_landing(&self, state: &str, sha: &str) {
    let record = LandingRecord {
      final_step_taken: false,
      approved_sha: None,
      state: state.to_string(),
      repo: "synthetic/synthetic".to_string(),
      base: "main".to_string(),
      sha: sha.to_string(),
      pr_url: None,
      checks: Vec::new(),
      head_pushed_at: None,
      ci_passed_at: None,
      pushed_at: None,
      rebase_retries: 0,
      queue_ref: None,
      base_before: None,
      fix_rounds: 0,
      prior_write: None,
      new_failures: None,
      screenshot_check: None,
      error: None,
    };
    write_landing_record(&self.session_dir(), &record).unwrap();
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
    let run = RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some(WORK_RUN.to_string()),
      repo_path: self.work.repo_path.clone(),
      review_start_sha: start.map(str::to_string),
      started_at: Some(UtcDateTime::parse("2026-12-17T11:00:00Z").unwrap()),
      ..super::worker_run_record(&self.meta.id, run_id, backend, None)
    };
    let store = &self.tasks.features.store;
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &self.meta.id, run.clone(), None).await.unwrap();
    drop(guard);
    if let Some(outcome) = outcome {
      store
        .append_chat_event(&self.meta.id, json!({"type":"run_finished","run_id":run_id,"outcome":outcome}))
        .await
        .unwrap();
    }
    run
  }
}

/// A task whose work run ran on the `fable` option and succeeded. The Claude login is set, so `fable` is a selectable
/// reviewer, and the launches are held.
async fn fixture(request_id: &str) -> Fixture {
  let home = tempfile::tempdir().expect("temporary directory is available");
  let login = home.path().join("login");
  test_fixtures::write_login(&login);
  let tasks =
    test_fixtures::claude_tasks(&home.path().join("home"), &test_fixtures::claude_config(Some(login.as_path())));
  tasks.adapter.let_go_launches().await.expect("the launches are held");
  let meta = test_fixtures::manager_session(&tasks.features, request_id, "fable", None, "claude-review-spawn").await;
  let work = RunRecord {
    kind: RunKind::Work,
    repo_path: Some("/synthetic/repo".to_string()),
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
    .append_chat_event(&meta.id, json!({"type":"run_finished","run_id":WORK_RUN,"outcome":"success"}))
    .await
    .unwrap();
  Fixture { _home: home, tasks, meta, work }
}

fn moved_head() -> String {
  "b".repeat(40)
}

fn first_start() -> String {
  "a".repeat(40)
}

/// A review of the moved head that its own attempt registered, recorded with `outcome`.
async fn moved_review(fixture: &Fixture, attempt: usize, backend: &str, outcome: &str) -> RunRecord {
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
  let started = fixture.adapter().spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run).await.unwrap();
  assert!(!started, "no record, no follow-up");
  assert_eq!(fixture.reviews().len(), 1, "only the first review is registered");
}

#[tokio::test]
async fn a_landing_record_that_is_not_review_needed_starts_no_moved_head_review() {
  let fixture = fixture("moved-head-other-state").await;
  fixture.write_landing("ci-failed", &moved_head());
  let run = first_review(&fixture, "reviewer-a").await;
  let started = fixture.adapter().spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run).await.unwrap();
  assert!(!started, "a record that is not review-needed starts nothing");
  assert_eq!(fixture.reviews().len(), 1, "only the first review is registered");
}

#[tokio::test]
async fn a_review_that_already_reads_the_moved_head_starts_no_second_one() {
  let fixture = fixture("moved-head-own-start").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let run = moved_review(&fixture, 2, "reviewer-b", "success").await;
  let started = fixture.adapter().spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run).await.unwrap();
  assert!(!started, "the run reads the head its record names");
  assert_eq!(fixture.reviews().len(), 1, "no review is added");
}

#[tokio::test]
async fn a_replayed_follow_up_finds_the_review_it_queued_and_queues_none() {
  let fixture = fixture("moved-head-replay").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let run = first_review(&fixture, "reviewer-a").await;
  moved_review(&fixture, 2, "reviewer-b", "success").await;
  let started = fixture.adapter().spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run).await.unwrap();
  assert!(started, "the follow-up ends here: its review already exists");
  assert_eq!(fixture.reviews().len(), 2, "the replay adds no review");
}

#[tokio::test]
async fn a_moved_head_with_a_selectable_reviewer_queues_one_review_that_starts_at_the_head() {
  let fixture = fixture("moved-head-spawn").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  let run = first_review(&fixture, "reviewer-a").await;
  let started = fixture.adapter().spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run).await.unwrap();
  assert!(started, "the review is queued and the follow-up ends here");
  let queued = fixture.reviews_reading(&moved_head());
  assert_eq!(queued.len(), 1, "one review reads the moved head");
  assert_eq!(queued[0].id, fixture.review_id(2), "the review takes the next attempt number");
  assert_eq!(queued[0].backend.as_deref(), Some("fable"), "the selected reviewer is recorded");
}

#[tokio::test]
async fn a_final_review_record_queues_the_final_review_of_its_head() {
  let fixture = fixture("final-review-spawn").await;
  fixture.write_landing(STATE_FINAL_REVIEW_NEEDED, &moved_head());
  let run = first_review(&fixture, "reviewer-a").await;
  let started = fixture.adapter().spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run).await.unwrap();
  assert!(started, "the final review is queued and the follow-up ends here");
  assert_eq!(fixture.reviews_reading(&moved_head()).len(), 1, "one final review reads the moved head");
}

#[tokio::test]
async fn a_moved_head_with_no_selectable_reviewer_reports_blocked_and_queues_none() {
  let fixture = fixture("moved-head-no-reviewer").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  // The work ran on `fable`, and the one review so far also tried `fable`: no other backend is left to select.
  let run = first_review(&fixture, "fable").await;
  let started = fixture.adapter().spawn_moved_head_review(&fixture.meta.id, &fixture.work, &run).await.unwrap();
  assert!(started, "a blocked report ends the follow-up");
  assert!(fixture.reviews_reading(&moved_head()).is_empty(), "no review of the moved head is queued");
}

#[tokio::test]
async fn a_moved_head_review_that_fails_is_started_once_more() {
  let fixture = fixture("moved-head-failed").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  let failed = moved_review(&fixture, 2, "reviewer-b", "failed").await;
  fixture.adapter().after_review_run(&fixture.meta, &failed, "failed", None, Vec::new(), false).await.unwrap();
  assert_eq!(fixture.reviews_reading(&moved_head()).len(), 2, "the failed review is started once more");
}

#[tokio::test]
async fn a_moved_head_review_that_is_interrupted_is_started_once_more() {
  let fixture = fixture("moved-head-interrupted").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  let stopped = moved_review(&fixture, 2, "reviewer-b", "interrupted").await;
  fixture.adapter().after_review_run(&fixture.meta, &stopped, "interrupted", None, Vec::new(), false).await.unwrap();
  assert_eq!(fixture.reviews_reading(&moved_head()).len(), 2, "the stopped review is started once more");
}

#[tokio::test]
async fn a_moved_head_review_that_fails_with_no_other_reviewer_is_not_retried() {
  let fixture = fixture("moved-head-retry-no-reviewer").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  // The work ran on `fable`, and the first review and the moved review tried both backends: none is left to select.
  first_review(&fixture, "fable").await;
  let failed = moved_review(&fixture, 2, "reviewer-b", "failed").await;
  fixture.adapter().after_review_run(&fixture.meta, &failed, "failed", None, Vec::new(), false).await.unwrap();
  assert_eq!(fixture.reviews_reading(&moved_head()).len(), 1, "no retry of the moved head is queued");
}

#[tokio::test]
async fn a_moved_head_review_whose_retry_also_fails_is_not_started_a_third_time() {
  let fixture = fixture("moved-head-retry-failed").await;
  fixture.write_landing(STATE_REVIEW_NEEDED, &moved_head());
  first_review(&fixture, "reviewer-a").await;
  moved_review(&fixture, 2, "reviewer-b", "failed").await;
  let retry = moved_review(&fixture, 3, "reviewer-b", "failed").await;
  fixture.adapter().after_review_run(&fixture.meta, &retry, "failed", None, Vec::new(), false).await.unwrap();
  assert_eq!(fixture.reviews_reading(&moved_head()).len(), 2, "the retry is the last attempt of the moved head");
}

#[tokio::test]
async fn a_first_review_that_fails_is_retried_at_the_first_review_start() {
  // The first review's own retry keeps the start that the first attempt recorded, not the moved head.
  let fixture = fixture("first-review-failed").await;
  let failed = first_review_run_failed(&fixture).await;
  fixture.adapter().after_review_run(&fixture.meta, &failed, "failed", None, Vec::new(), false).await.unwrap();
  let retries = fixture.reviews_reading(&first_start());
  assert_eq!(retries.len(), 2, "the first review and its retry both start at the first start");
  assert!(retries.iter().any(|run| run.id == fixture.review_id(2)), "the retry takes the next attempt number");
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
  let later = RunRecord { started_at: None, ..super::worker_run_record(&fixture.meta.id, "run-later", "fable", None) };
  store.register_run_locked(&guard, &fixture.meta.id, later, None).await.unwrap();
  drop(guard);
  fixture
    .adapter()
    .after_worker_run_inner(&fixture.meta, &failed, "failed", false, EndSource::Recovered)
    .await
    .unwrap();
  assert_eq!(
    fixture.reviews_reading(&first_start()).len(),
    1,
    "a failed review that a start settles starts no retry while the queued later run waits"
  );
}
