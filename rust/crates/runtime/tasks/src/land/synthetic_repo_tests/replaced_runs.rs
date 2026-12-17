//! The verdict of a head whose push check GitHub replaced before it started: the verdict comes from the first later commit
//! of main that ran the check, and a failure of that run counts against that commit alone.

use super::newest_main::WATCH_LEFT_SECS;
use super::*;

/// The push run of `name` that GitHub replaced before it started: its workflow run concluded `cancelled`, and its check
/// never started, so it holds no verdict.
fn replaced_push(name: &str) -> ObservedRun {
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
