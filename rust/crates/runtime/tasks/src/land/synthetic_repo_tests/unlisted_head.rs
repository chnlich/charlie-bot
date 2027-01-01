//! A head in a repository that holds no required-checks list. The CI gate does not hold such a head: no check of it
//! is read, a pull request merges with no check wait, and a landing records `landed-no-ci`.

use super::*;
use crate::land::head_gate::PrHeadGate;
use crate::land::main_verdict::Watch;

/// A task on a repository whose default branch declares a pull_request workflow and holds no required-checks list: its
/// landing context, its clone and the head sha.
fn unlisted_task(root: &Path) -> (TaskLanding, PathBuf, String) {
  gated_repo_listing(root, "main", None);
  let work = task_clone(root, "task");
  let ctx = venue(&work, "task", SESSION_A);
  let sha = head(&work);
  (ctx, work, sha)
}

/// A workflow run of a pull_request workflow that concluded `conclusion`, or is still going when it is `None`. Its id
/// orders it among the runs of its name.
fn workflow_run(name: &str, conclusion: Option<&str>, id: i64) -> ObservedRun {
  ObservedRun {
    run_conclusion: conclusion.map(str::to_string),
    id,
    ..synthetic_run(name, "pull_request", conclusion)
  }
}

/// The watch of a head judged from now, with the synthetic cadence and a bound of ten minutes.
fn fresh_watch(since: &str) -> Watch<'_> {
  Watch { since, cadence: CADENCE, limit_secs: 600 }
}

/// A pull request whose head holds no required list merges with no check read: its failing check is never read, so it
/// does not hold the merge.
#[tokio::test]
#[ignore = "integration"]
async fn a_pr_head_without_the_required_list_merges_with_no_check_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, sha) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  remote.script(&sha, vec![vec![workflow_run("rust-test", Some("failure"), 1)]]);
  let since = now_rfc3339();
  let gate = head_gate::judge_pr_head(&remote, &ctx, &sha, fresh_watch(&since))
    .await
    .expect("the gate judges the head");
  assert!(matches!(gate, PrHeadGate::NotHeld), "a head without the list is not held by the gate");
  assert_eq!(remote.reads_of(&sha), 0, "no check of the head is read");
}

/// A queued head without the required list lands with no check read: it reaches main, and its record is
/// `landed-no-ci`, which the write records when the gate does not hold the head.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_head_without_the_required_list_records_landed_no_ci_with_no_check_read() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_unlisted_task(root.path(), SESSION_NO_LIST).await;
  let ctx = TaskLanding::load(&home, SESSION_NO_LIST, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![vec![workflow_run("rust-test", Some("failure"), 1)]]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDED_NO_CI, "{:?}", record.error);
  assert!(record.pushed_at.is_some(), "the head reached main");
  assert_eq!(remote.reads_of(&sha), 0, "no check of the head is read");
}

/// A queued head that main's list reaches through the rebase is refused: its gate was decided at queue entry without the
/// list, so it would reach main with no CI judgment. The landing records an error that names the list, and main keeps
/// its tip.
#[tokio::test]
#[ignore = "integration"]
async fn a_queued_head_that_the_rebase_gives_the_required_list_is_not_written() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, _work, sha) = queued_unlisted_task(root.path(), SESSION_NO_LIST).await;
  let ctx = TaskLanding::load(&home, SESSION_NO_LIST, &test_config(&home))
    .await
    .expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  fs::create_dir(outside.join("dev")).expect("the dev directory is created");
  push_main_writing(&outside, "dev/required-checks.txt", "rust-test\n").await;
  let origin = root.path().join("origin.git");
  let main_before = git_async(&origin, &["rev-parse", "main"]).await.expect("main has a tip");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![vec![workflow_run("rust-test", Some("success"), 1)]]);
  let record = land_scripted(&home, &ctx, &sha, &remote).await;
  assert_eq!(record.state, STATE_LANDING_ERROR, "{:?}", record.error);
  assert!(record.pushed_at.is_none(), "the head is not written to main");
  let error = record.error.as_deref().unwrap_or("");
  assert!(error.contains("dev/required-checks.txt"), "the error names the list: {error}");
  let main_after = git_async(&origin, &["rev-parse", "main"]).await.expect("main has a tip");
  assert_eq!(main_after, main_before, "main keeps its tip");
}

/// A head that git cannot read is an error that names the head, not a gate that was skipped, and no check of it
/// is read.
#[tokio::test]
#[ignore = "integration"]
async fn a_head_that_cannot_be_read_is_an_error_naming_the_head() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (ctx, work, _) = unlisted_task(root.path());
  let remote = QueueRemote::new(&work);
  let missing = "0".repeat(40);
  let since = now_rfc3339();
  match head_gate::judge_pr_head(&remote, &ctx, &missing, fresh_watch(&since)).await {
    Err(error) => {
      assert!(format!("{error:#}").contains(&missing), "the error names the head: {error:#}")
    }
    Ok(_) => panic!("a head that cannot be read is not judged"),
  }
  assert_eq!(remote.reads_of(&missing), 0, "no check of an unread head is read");
}

/// A queued task on a repository that holds no required-checks list.
async fn queued_unlisted_task(root: &Path, session_id: &str) -> (PathBuf, PathBuf, String) {
  queued_task_in(gated_repo_listing(root, "main", None), root, session_id, |_| {}).await
}
