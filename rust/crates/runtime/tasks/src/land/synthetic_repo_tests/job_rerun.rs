//! The rerun that a head's gate makes of a required job GitHub cancelled from outside, on the synthetic repository. A
//! cancelled job is rerun once when no failure of the head counts; a rerun cancelled again ends the head unsettled; a
//! counting failure ends the head with no rerun; and a rerun GitHub has not listed holds the head only to the bound.

use super::*;

/// The session of the landing whose cancelled integration job is rerun and passes.
const SESSION_RERUN_LANDS: &str = "00000000-0000-4000-8000-000000000067";
/// The session of the gate whose cancelled integration job sits beside a counting failure.
const SESSION_RERUN_COUNTED: &str = "00000000-0000-4000-8000-000000000068";

/// A cancelled integration job is rerun once, and the landing lands on the green rerun: the cancelled run holds no verdict,
/// so the gate reruns it, and the run that GitHub lists after the rerun is what the landing judges.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_integration_job_is_rerun_once_and_the_landing_lands_on_its_green_rerun() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_RERUN_LANDS).await;
  let ctx = TaskLanding::load(&home, SESSION_RERUN_LANDS, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let cancelled = synthetic_run("rust-integration", "pull_request", Some("cancelled"));
  // GitHub lists the cancelled run beside its rerun, which is the newest run of the check.
  let rerun = ObservedRun { id: 2, ..synthetic_run("rust-integration", "pull_request", Some("success")) };
  let mut listed = integration_runs(&[]);
  listed.retain(|run| !(run.name == "rust-integration" && run.event.as_deref() == Some("pull_request")));
  listed.extend([cancelled.clone(), rerun]);
  remote.script(&sha, vec![integration_runs(std::slice::from_ref(&cancelled)), listed]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_LANDED, "the rerun passes, so the head lands");
  assert_eq!(*remote.reruns.lock().expect("the reruns lock"), ["rust-integration"], "the cancelled job is rerun once");
  assert_eq!(main_tip(&outside).await, sha, "the head reached main");
}

/// A required job cancelled again after its rerun holds no verdict: the head is unsettled with no queue entry, nothing reaches
/// main, and the job is not rerun a second time.
#[tokio::test]
#[ignore = "integration"]
async fn a_required_job_cancelled_again_after_its_rerun_is_unsettled_with_no_queue_entry() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let first = synthetic_run("rust-test", "pull_request", Some("cancelled"));
  let again = ObservedRun { id: 2, ..synthetic_run("rust-test", "pull_request", Some("cancelled")) };
  let mut listed = synthetic_runs(&[]);
  listed.retain(|run| !(run.name == "rust-test" && run.event.as_deref() == Some("pull_request")));
  listed.extend([first.clone(), again]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&first)), listed]);

  let record = land_scripted(&home, &ctx, &sha, &remote).await;

  assert_eq!(record.state, STATE_CI_TIMEOUT, "the job cancelled again holds no verdict");
  let error = record.error.as_deref().unwrap_or_default();
  assert!(error.contains("rust-test (pull_request) cancelled after its rerun"), "the result names the job: {error}");
  assert_eq!(*remote.reruns.lock().expect("the reruns lock"), ["rust-test"], "the job is rerun once");
  assert_eq!(record.pushed_at, None, "nothing reached main");
  assert_eq!(main_tip(&outside).await, base, "main is unchanged");
  assert!(ctx.queue_site().read().await.expect("the queue reads").entries.is_empty(), "no queue entry is made");
}

/// A cancelled integration job beside a failure that counts ends the head before any rerun: the result names the failure,
/// and no job is rerun. The cancelled job is not what the result names.
#[tokio::test]
#[ignore = "integration"]
async fn a_counting_failure_ends_the_head_without_rerunning_a_cancelled_job() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, sha) = integration_task(root.path(), SESSION_RERUN_COUNTED).await;
  let ctx = TaskLanding::load(&home, SESSION_RERUN_COUNTED, &test_config(&home)).await.expect("the task session loads");
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let cancelled = synthetic_run("rust-integration", "pull_request", Some("cancelled"));
  let failing = red("node-integration", "pull_request");
  remote.fails(&sha, &failing, &["x"]);
  remote.script(&sha, vec![integration_runs(&[cancelled, failing])]);
  let since = now_rfc3339();
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Refused { new, .. } = gate else {
    panic!("a failure that counts refuses the head before any cancelled job is rerun");
  };
  let names: Vec<(String, Option<String>)> = new.into_iter().map(|failure| (failure.check, failure.test)).collect();
  assert_eq!(names, [named("node-integration", Some("x"))], "the counting failure is named");
  assert!(remote.reruns.lock().expect("the reruns lock").is_empty(), "no job is rerun past a counting failure");
}

/// A rerun that GitHub has not listed holds the head while the bound lasts, and no longer: the result names the rerun's job,
/// and the wait ends at the bound with that job still pending.
#[tokio::test]
#[ignore = "integration"]
async fn a_rerun_github_has_not_listed_holds_the_head_only_to_the_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let cancelled = synthetic_run("rust-test", "pull_request", Some("cancelled"));
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&cancelled))]);
  let watch = main_verdict::Watch { since: LONG_AGO, cadence: CADENCE, limit_secs: 60 };

  let gate = head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { named, .. } = gate else {
    panic!("a rerun that GitHub has not listed ends the wait at the bound");
  };
  assert!(
    named.contains("have not finished within 60 s: rust-test (pull_request)"),
    "the result names the rerun: {named}"
  );
  assert_eq!(*remote.reruns.lock().expect("the reruns lock"), ["rust-test"], "the job is rerun once");
}
