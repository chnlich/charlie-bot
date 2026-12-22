//! The head gate's wait for a required pull_request check that has not registered yet. A check whose run has registered its
//! other jobs is running and waits under `TIMEOUT_SECS`; a check that no job of its run registered is not started at
//! `NOT_STARTED_SECS`. The answers below are GitHub's, read through `join_runs`.

use serde_json::{Value, json};

use crate::github_api::EtagCache;

use super::super::ci_gate::{NOT_STARTED_SECS, join_runs};
use super::super::shared::workflow_files_at;
use super::super::tests::scripted_gh;
use super::*;

/// The head's runs as `join_runs` reads GitHub's `(check runs, workflow runs)` answers for it, with
/// the workflow files of the head's own commit.
async fn replayed_runs(ctx: &TaskLanding, sha: &str, answers: (Value, Value)) -> Vec<ObservedRun> {
  let workflows =
    workflow_files_at(&ctx.worktree, sha).await.expect("the head's workflow files read");
  let gh = scripted_gh(vec![("check-runs", answers.0), ("actions/runs", answers.1)]);
  let joined = join_runs(&gh, &EtagCache::default(), "synthetic/charlie-bot", sha, &workflows)
    .await
    .expect("the runs read");
  let RunsRead::Runs(runs) = joined else {
    panic!("the limit is not spent");
  };
  runs
}

/// GitHub's answers for the head's pull_request run: its check runs are `checks`, and its own conclusion is
/// `run_conclusion`, `null` while it runs.
fn pr_run_answers(checks: Value, run_conclusion: Value) -> (Value, Value) {
  let workflow_runs = json!({ "workflow_runs": [
    { "id": 51, "check_suite_id": 23, "event": "pull_request", "conclusion": run_conclusion,
      "path": ".github/workflows/ci.yml", "jobs_url": SYNTHETIC_JOBS_URL },
  ] });
  (json!({ "check_runs": checks }), workflow_runs)
}

/// A check run of `name` on the head's pull_request suite, which GitHub registered: it runs while `conclusion` is `null`.
fn pr_check(id: i64, name: &str, conclusion: Option<&str>) -> Value {
  let status = if conclusion.is_some() { "completed" } else { "in_progress" };
  let completed_at = conclusion.map(|_| "2026-12-17T17:20:00Z");
  json!({ "id": id, "name": name, "status": status, "conclusion": conclusion,
    "started_at": "2026-12-17T17:15:47Z", "completed_at": completed_at, "check_suite": { "id": 23 } })
}

/// A required check that its run has not registered yet waits while the run's other job is in progress: at 700 s it is
/// running, not missing, so the head is judged once the check registers and passes.
#[tokio::test]
#[ignore = "integration"]
async fn a_required_check_waits_past_the_not_started_bound_while_its_run_has_started_jobs() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let waiting = pr_run_answers(json!([pr_check(32, "rust-test", None)]), Value::Null);
  let green = pr_run_answers(
    json!([pr_check(32, "rust-test", Some("success")), pr_check(33, "Lint", Some("success"))]),
    json!("success"),
  );
  let remote = QueueRemote::new(&outside);
  remote.script(
    &sha,
    vec![replayed_runs(&ctx, &sha, waiting).await, replayed_runs(&ctx, &sha, green).await],
  );
  let since = seconds_ago(700);
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  assert!(
    matches!(gate, head_gate::HeadGate::Clear { .. }),
    "the head waits for its running check and then clears"
  );
  assert_eq!(remote.reads_of(&sha), 2, "the head is read until its running check settles");
}

/// A required check that no job of its run registered is not started: past `NOT_STARTED_SECS` the head is unsettled as
/// not started, and it names the check.
#[tokio::test]
#[ignore = "integration"]
async fn a_required_check_no_job_of_its_run_registered_is_not_started_past_the_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let idle = pr_run_answers(json!([]), Value::Null);
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![replayed_runs(&ctx, &sha, idle).await]);
  let since = seconds_ago(700);
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { not_started, named, .. } = gate else {
    panic!("a check no job of its run registered is unsettled once the bound passes");
  };
  assert!(not_started, "{named}");
  assert!(named.contains("rust-test (pull_request)"), "{named}");
  assert_eq!(remote.reads_of(&sha), 1, "the bound ends the wait at the first read past it");
}

/// A run that concluded without registering `rust-test`, because its upstream `Lint` failed, gives the check no row. The
/// head is unsettled as not started at `NOT_STARTED_SECS`, long before `TIMEOUT_SECS`.
#[tokio::test]
#[ignore = "integration"]
async fn a_required_check_that_a_concluded_run_never_registered_is_not_started_before_the_timeout()
{
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let upstream_failed =
    pr_run_answers(json!([pr_check(33, "Lint", Some("failure"))]), json!("failure"));
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![replayed_runs(&ctx, &sha, upstream_failed).await]);
  let since = seconds_ago(NOT_STARTED_SECS + 100);
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  let head_gate::HeadGate::Unsettled { not_started, named, .. } = gate else {
    panic!("a required check that its concluded run never registered is unsettled");
  };
  assert!(not_started, "{named}");
  assert!(named.contains("rust-test (pull_request)"), "{named}");
  assert_eq!(remote.reads_of(&sha), 1, "the verdict comes on the first read, not at the timeout");
}

/// A required check that registers and passes after 25 minutes passes: it waits while it is missing and running, then the
/// head clears on its green verdict.
#[tokio::test]
#[ignore = "integration"]
async fn a_required_check_registered_and_passing_after_twenty_five_minutes_passes() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_home, ctx, sha, _base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let registered = pr_run_answers(json!([pr_check(32, "rust-test", Some("success"))]), Value::Null);
  let green = pr_run_answers(
    json!([pr_check(32, "rust-test", Some("success")), pr_check(33, "Lint", Some("success"))]),
    json!("success"),
  );
  let remote = QueueRemote::new(&outside);
  remote.script(
    &sha,
    vec![replayed_runs(&ctx, &sha, registered).await, replayed_runs(&ctx, &sha, green).await],
  );
  let since = seconds_ago(1500);
  let watch = main_verdict::Watch { since: &since, cadence: CADENCE, limit_secs: TIMEOUT_SECS };

  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");

  assert!(
    matches!(gate, head_gate::HeadGate::Clear { .. }),
    "a registered, passing check clears the head"
  );
  assert_eq!(remote.reads_of(&sha), 2, "the head waits for the check it has not registered yet");
}
