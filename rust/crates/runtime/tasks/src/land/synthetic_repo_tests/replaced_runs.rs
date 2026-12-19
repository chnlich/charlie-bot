//! The verdict of a head whose push check GitHub replaced before it started: the verdict comes
//! from the first later commit of main that ran the check, and a failure of that run counts
//! against that commit alone. A push run that waits for its turn is pending until it concludes.

use serde_json::{Value, json};

use crate::github_api::EtagCache;

use super::super::ci_gate::{NOT_STARTED_SECS, RunsRead, join_runs};
use super::super::shared::workflow_files_at;
use super::super::tests::scripted_gh;
use super::newest_main::WATCH_LEFT_SECS;
use super::*;

/// The push run of `name` that GitHub replaced before it started: its workflow run concluded `cancelled`, and its check
/// never started, so it holds no verdict.
pub(super) fn replaced_push(name: &str) -> ObservedRun {
  ObservedRun { run_conclusion: Some("cancelled".to_string()), ..synthetic_run(name, "push", None) }
}

/// The record of `sha` written to main after `base`, pushed so that the watch has `WATCH_LEFT_SECS` left of its bound.
fn written_after(sha: &str, base: &str) -> LandingRecord {
  let pushed_at = seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS);
  LandingRecord { pushed_at: Some(pushed_at), base_before: Some(base.to_string()), ..queue_record(701, sha) }
}

/// A head whose own checks ran green on both events lands on those runs, with no verdict read from a later commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_with_its_own_green_runs_lands_on_them() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![synthetic_runs(&[])]);
  let record =
    post_merge::observe(&remote, &ctx, written_after(&sha, &base), CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  assert!(record.error.is_none(), "{record:?}");
}

/// The head's push check was replaced, and the first later commit of main ran it green: the head lands, and the record
/// names that commit as the verdict of the check.
#[tokio::test]
#[ignore = "integration"]
async fn a_replaced_check_takes_the_verdict_of_a_later_green_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![synthetic_runs(&[replaced_push("rust-test")])]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  let record =
    post_merge::observe(&remote, &ctx, written_after(&sha, &base), CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  assert!(record.error.as_deref().unwrap_or_default().contains(&later), "{record:?}");
}

/// The head's push check was replaced, and the first later commit of main ran it red. The head lands and names that
/// commit; the failure counts against that commit alone, which records it as new, and the head holds none.
#[tokio::test]
#[ignore = "integration"]
async fn a_replaced_check_takes_the_verdict_of_a_later_red_commit_that_alone_gets_the_failure() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![synthetic_runs(&[replaced_push("rust-test")])]);
  let failing = red("rust-test", "push");
  let red_commit = advance_main(&outside).await;
  remote.fails(&red_commit, &failing, &["land::tests::breaks"]);
  remote.script(&red_commit, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let head_record =
    post_merge::observe(&remote, &ctx, written_after(&sha, &base), CADENCE).await.expect("the head observes");
  assert_eq!(head_record.state, STATE_LANDED, "{:?}", head_record.error);
  assert!(head_record.new_failures.is_none(), "{head_record:?}");
  assert!(head_record.error.as_deref().unwrap_or_default().contains(&red_commit), "{head_record:?}");
  let red_written = LandingRecord { prior_write: Some(sha.clone()), ..written_after(&red_commit, &sha) };
  let red_record = post_merge::observe(&remote, &ctx, red_written, CADENCE).await.expect("the red commit observes");
  assert_eq!(red_record.state, STATE_CI_FAILED, "{:?}", red_record.error);
  let names: Vec<String> =
    red_record.new_failures.iter().flatten().filter_map(|failure| failure.test.clone()).collect();
  assert_eq!(names, ["land::tests::breaks".to_string()], "{red_record:?}");
}

/// The head's push check was replaced, and no commit of main after it ran the check inside the watch's bound: the watch
/// ends as `ci-timeout`, and the record names the check that has no verdict.
#[tokio::test]
#[ignore = "integration"]
async fn a_replaced_check_with_no_later_run_inside_the_bound_times_out() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![synthetic_runs(&[replaced_push("rust-test")])]);
  let record =
    post_merge::observe(&remote, &ctx, written_after(&sha, &base), CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_TIMEOUT, "{:?}", record.error);
  assert!(record.error.as_deref().unwrap_or_default().contains("rust-test"), "{record:?}");
}

/// The head's CI push run was cancelled before any job started, as GitHub cancelled the CI push run
/// of 79ac7d538b: no check run of that run exists, its jobs join as replaced push rows, and the
/// first later commit of main that ran each job gives its verdict. The record lands and names that
/// commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_push_run_cancelled_before_any_job_takes_the_verdict_of_a_later_green_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let head = replayed_runs(&ctx, &sha, cancelled_before_start_answers()).await;
  remote.script(&sha, vec![head]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  let record =
    post_merge::observe(&remote, &ctx, written_after(&sha, &base), CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  assert!(record.error.as_deref().unwrap_or_default().contains(&later), "{record:?}");
}

/// The head's CI push run waited for its turn in main's concurrency group past the not-started
/// bound, with no job created, as PR #7293's Integration run did. The wait is CI time that
/// `TIMEOUT_SECS` bounds, not a missing check: the watch keeps waiting, and the head lands once the
/// run concluded green.
#[tokio::test]
#[ignore = "integration"]
async fn a_push_run_waiting_for_its_turn_past_the_not_started_bound_lands_on_its_conclusion() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let waiting = replayed_runs(&ctx, &sha, waiting_for_turn_answers()).await;
  let concluded = replayed_runs(&ctx, &sha, concluded_answers()).await;
  remote.script(&sha, vec![waiting, concluded]);
  let pushed_at = seconds_ago(NOT_STARTED_SECS + 100);
  let written = LandingRecord { pushed_at: Some(pushed_at), base_before: Some(base), ..queue_record(701, &sha) };
  let record = post_merge::observe(&remote, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  assert!(record.error.is_none(), "{record:?}");
}

/// The head's required push checks have no run at all: their CI push run is absent, and the
/// pull_request runs are skipped. Nothing replaced them, so the watch cannot settle and ends as
/// `ci-not-started`.
#[tokio::test]
#[ignore = "integration"]
async fn a_required_push_check_with_no_run_on_the_head_ends_ci_not_started() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let checks = json!({ "check_runs": [
    { "id": 1001, "name": "rust-test", "status": "completed", "conclusion": "skipped",
      "started_at": SYNTHETIC_STARTED, "check_suite": { "id": 702 } },
    { "id": 1002, "name": "Lint", "status": "completed", "conclusion": "skipped",
      "started_at": SYNTHETIC_STARTED, "check_suite": { "id": 702 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 51, "check_suite_id": 702, "event": "pull_request", "conclusion": "skipped",
      "path": ".github/workflows/ci.yml", "jobs_url": SYNTHETIC_JOBS_URL },
  ] });
  let head = replayed_runs(&ctx, &sha, (checks, workflow_runs)).await;
  remote.script(&sha, vec![head]);
  let record =
    post_merge::observe(&remote, &ctx, written_after(&sha, &base), CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_CI_NOT_STARTED, "{:?}", record.error);
  assert!(record.error.as_deref().unwrap_or_default().contains("rust-test (push)"), "{record:?}");
}

/// The head's runs as `join_runs` reads GitHub's `(check runs, workflow runs)` answers for it, with
/// the workflow files of the head's own commit.
pub(super) async fn replayed_runs(ctx: &TaskLanding, sha: &str, answers: (Value, Value)) -> Vec<ObservedRun> {
  let workflows = workflow_files_at(&ctx.worktree, sha).await.expect("the head's workflow files read");
  let gh = scripted_gh(vec![("check-runs", answers.0), ("actions/runs", answers.1)]);
  let joined =
    join_runs(&gh, &EtagCache::default(), "synthetic/charlie-bot", sha, &workflows).await.expect("the runs read");
  let RunsRead::Runs(runs) = joined else {
    panic!("the limit is not spent");
  };
  runs
}

/// GitHub's answers for a head whose CI push run waits for its turn: the run has no job yet, so it
/// holds no check run.
fn waiting_for_turn_answers() -> (Value, Value) {
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 50, "check_suite_id": 701, "event": "push", "conclusion": null,
      "path": ".github/workflows/ci.yml", "jobs_url": SYNTHETIC_JOBS_URL },
  ] });
  (json!({ "check_runs": [] }), workflow_runs)
}

/// GitHub's answers once that run's jobs ran and the run concluded green.
fn concluded_answers() -> (Value, Value) {
  let checks = json!({ "check_runs": [
    { "id": 1001, "name": "rust-test", "status": "completed", "conclusion": "success",
      "started_at": SYNTHETIC_STARTED, "check_suite": { "id": 701 } },
    { "id": 1002, "name": "Lint", "status": "completed", "conclusion": "success",
      "started_at": SYNTHETIC_STARTED, "check_suite": { "id": 701 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 50, "check_suite_id": 701, "event": "push", "conclusion": "success",
      "path": ".github/workflows/ci.yml", "jobs_url": SYNTHETIC_JOBS_URL },
  ] });
  (checks, workflow_runs)
}

/// GitHub's answers for a head whose CI push run was cancelled before any job started: the run
/// holds no check run, and its pull_request run of the same head was skipped.
fn cancelled_before_start_answers() -> (Value, Value) {
  let checks = json!({ "check_runs": [
    { "id": 1001, "name": "rust-test", "status": "completed", "conclusion": "skipped",
      "started_at": SYNTHETIC_STARTED, "check_suite": { "id": 702 } },
    { "id": 1002, "name": "Lint", "status": "completed", "conclusion": "skipped",
      "started_at": SYNTHETIC_STARTED, "check_suite": { "id": 702 } },
  ] });
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 50, "check_suite_id": 701, "event": "push", "conclusion": "cancelled",
      "path": ".github/workflows/ci.yml", "jobs_url": SYNTHETIC_JOBS_URL },
    { "id": 51, "check_suite_id": 702, "event": "pull_request", "conclusion": "skipped",
      "path": ".github/workflows/ci.yml", "jobs_url": SYNTHETIC_JOBS_URL },
  ] });
  (checks, workflow_runs)
}

/// The head's base has a push run that GitHub cancelled before it started, so the base holds no verdict of that check.
/// The base wait takes the verdict of the first later commit of main whose run was not replaced, once that run
/// concludes: a green run settles the base.
#[tokio::test]
#[ignore = "integration"]
async fn a_base_whose_push_run_was_cancelled_before_it_started_takes_the_verdict_of_a_later_green_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, _, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&base, vec![synthetic_runs(&[replaced_push("rust-test")])]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[synthetic_run("rust-test", "push", Some("success"))])]);
  let pushed_at = now_rfc3339();
  let mut clock = super::super::watch_clock::WatchClock::start(&pushed_at, CADENCE.poll).expect("the clock starts");
  let watch = super::super::main_verdict::Watch { since: &pushed_at, cadence: CADENCE, limit_secs: TIMEOUT_SECS };
  let read =
    super::super::head_gate::await_base(&remote, &ctx, &base, &mut clock, watch).await.expect("the base is read");
  assert!(matches!(read, super::super::head_gate::BaseRead::Settled(_)), "the base takes the later green verdict");
}

/// The landing of `sha` wrote main, and its watch ended `ci-not-started` before the later commit's run concluded. Its
/// push runs were then cancelled before any job started, which GitHub reports for a run that a newer push replaced. A
/// repeat call re-judges the stored record: the later commit's green run is the verdict, and the record lands with a
/// note that names that commit. Main is not written again.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_takes_the_later_green_verdict_for_a_stored_ci_not_started_record() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_LANDED);
  let replaced = replayed_runs(&ctx, &sha, cancelled_before_start_answers()).await;
  remote.script(&sha, vec![replaced]);
  let later = advance_main(&outside).await;
  remote.script(&later, vec![synthetic_runs(&[])]);
  let stored = LandingRecord {
    state: STATE_CI_NOT_STARTED.to_string(),
    base_before: Some(base),
    pushed_at: Some(seconds_ago(NOT_STARTED_SECS + 100)),
    ..queue_record(701, &sha)
  };
  write_landing_record(&ctx.session_dir, &stored).expect("the record is written");
  let tip = main_tip(&work).await;

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_LANDED, "{:?}", read.error);
  assert!(read.error.as_deref().unwrap_or_default().contains(&later), "the note names the later run: {read:?}");
  let reread = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(reread.state, STATE_LANDED, "the read is stored");
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");
}

/// A stored `ci-not-started` record whose required push check has no run on its commit, and which main has no later
/// commit to take a verdict from: the repeat call reads the same missing check, so the record stays `ci-not-started`.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_keeps_ci_not_started_while_a_required_push_check_has_no_run() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_LANDED);
  let without_push = synthetic_runs(&[])
    .into_iter()
    .filter(|run| !(run.name == "rust-test" && run.event.as_deref() == Some("push")))
    .collect::<Vec<_>>();
  remote.script(&sha, vec![without_push]);
  let stored = LandingRecord {
    state: STATE_CI_NOT_STARTED.to_string(),
    base_before: Some(base),
    pushed_at: Some(seconds_ago(NOT_STARTED_SECS + 100)),
    ..queue_record(701, &sha)
  };
  write_landing_record(&ctx.session_dir, &stored).expect("the record is written");
  let tip = main_tip(&work).await;

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_CI_NOT_STARTED, "{:?}", read.error);
  let reread = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(reread.state, STATE_CI_NOT_STARTED, "the stored record stays ci-not-started");
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");
}

/// The landing of `sha` wrote main, and its watch ended `ci-not-started`. Its push runs were then cancelled before any
/// job started, and the first later commit of main ran the replaced check red. The failure counts against that commit
/// alone, so the repeat call lands the record with a note that names it, and the record holds no failure of its own.
/// The head's CI is read once.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_lands_on_a_later_red_verdict_that_alone_gets_the_failure() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_LANDED);
  let replaced = replayed_runs(&ctx, &sha, cancelled_before_start_answers()).await;
  remote.script(&sha, vec![replaced]);
  let failing = red("rust-test", "push");
  let red_commit = advance_main(&outside).await;
  remote.fails(&red_commit, &failing, &["land::tests::breaks"]);
  remote.script(&red_commit, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  let stored = LandingRecord {
    state: STATE_CI_NOT_STARTED.to_string(),
    base_before: Some(base),
    pushed_at: Some(seconds_ago(NOT_STARTED_SECS + 100)),
    ..queue_record(701, &sha)
  };
  write_landing_record(&ctx.session_dir, &stored).expect("the record is written");
  let tip = main_tip(&work).await;
  let head_reads = remote.reads_of(&sha);

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_LANDED, "{:?}", read.error);
  assert!(read.error.as_deref().unwrap_or_default().contains(&red_commit), "the note names the run: {read:?}");
  assert!(read.new_failures.is_none(), "{read:?}");
  assert_eq!(remote.reads_of(&sha) - head_reads, 1, "the repeat call reads the head's runs once");
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");
}

/// The landing of `sha` wrote main, and its watch ended `ci-not-started`. Its push `rust-test` was replaced, and its
/// own `Lint` push run failed. The first later commit of main still fails `Lint` on the same test, so the failure is
/// the head's: the repeat call ends `ci-failed`, naming it, and reads the head's CI once.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_call_ends_ci_failed_when_main_still_holds_a_failure_of_the_head() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  assert_eq!(land_scripted(&home, &ctx, &sha, &remote).await.state, STATE_LANDED);
  let head_lint = red("Lint", "push");
  remote.fails(&sha, &head_lint, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(&[replaced_push("rust-test"), head_lint.clone()])]);
  let later = advance_main(&outside).await;
  remote.fails(&later, &head_lint, &["land::tests::breaks"]);
  remote.script(&later, vec![synthetic_runs(std::slice::from_ref(&head_lint))]);
  let stored = LandingRecord {
    state: STATE_CI_NOT_STARTED.to_string(),
    base_before: Some(base),
    pushed_at: Some(seconds_ago(NOT_STARTED_SECS + 100)),
    ..queue_record(701, &sha)
  };
  write_landing_record(&ctx.session_dir, &stored).expect("the record is written");
  let tip = main_tip(&work).await;
  let head_reads = remote.reads_of(&sha);

  let read = land_in(&ctx, &RuntimeHooks::new(), &home, &LandOptions::default(), &remote)
    .await
    .expect("the repeat call returns");
  assert_eq!(read.state, STATE_CI_FAILED, "{:?}", read.error);
  let names: Vec<String> = read.new_failures.iter().flatten().filter_map(|failure| failure.test.clone()).collect();
  assert_eq!(names, ["land::tests::breaks".to_string()], "{read:?}");
  let reread = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record is written");
  assert_eq!(reread.state, STATE_CI_FAILED, "the stored record is ci-failed");
  assert_eq!(remote.reads_of(&sha) - head_reads, 1, "the repeat call reads the head's runs once");
  assert_eq!(main_tip(&work).await, tip, "the repeat call pushes nothing");
}
