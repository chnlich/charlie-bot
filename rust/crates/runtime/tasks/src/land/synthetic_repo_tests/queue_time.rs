//! The watches that use `TIMEOUT_SECS`, on a head, its base and main's walk: the time that a required check waits for a
//! runner is not CI time, and a check that runs past the bound still ends the wait.

use super::head_gate::BaseRead;
use super::head_gate::HeadGate;
use super::main_verdict::Watch;
use super::watch_clock::WatchClock;
use super::*;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The queue wait of the checks below: two hours, past `TIMEOUT_SECS` and well under `QUEUE_WAIT`.
const QUEUE_SECS: i64 = 2 * 60 * 60;

/// The RFC 3339 time `secs` seconds before now.
fn seconds_ago(secs: i64) -> String {
  let format = Rfc3339;
  (OffsetDateTime::now_utc() - time::Duration::seconds(secs))
    .format(&format)
    .expect("the time formats")
}

/// The reads of a check of `event` that waits for a runner for two hours and then passes, with its job listed on
/// `remote`. With `shard`, the queued job is a matrix shard that the required `rust-test` needs, and `rust-test` has
/// no check run until the shard ends.
fn queued_then_passing(remote: &QueueRemote, event: &str, shard: bool) -> Vec<Vec<ObservedRun>> {
  let since = seconds_ago(QUEUE_SECS);
  let started = seconds_ago(1);
  let (name, id) = if shard { ("shard (1)", 7) } else { ("rust-test", 1) };
  remote.job_created(id, &since);
  let queued = ObservedRun {
    id,
    queued: true,
    started_at: Some(since.clone()),
    ..synthetic_run(name, event, None)
  };
  let passed = ObservedRun {
    id,
    started_at: Some(started.clone()),
    ..synthetic_run(name, event, Some("success"))
  };
  if !shard {
    return vec![synthetic_runs(&[queued]), synthetic_runs(&[passed])];
  }
  remote.job_created(1, &started);
  let unstarted = ObservedRun {
    id: ci_gate::NO_CHECK_RUN,
    started_at: None,
    ..synthetic_run("rust-test", event, None)
  };
  let summary =
    ObservedRun { started_at: Some(started), ..synthetic_run("rust-test", event, Some("success")) };
  let mut waiting = synthetic_runs(&[unstarted]);
  waiting.push(queued);
  let mut done = synthetic_runs(&[summary]);
  done.push(passed);
  vec![waiting, done]
}

/// The watch of a push `pushed_secs` ago with the bound `TIMEOUT_SECS`.
fn watch_from(since: &str) -> Watch<'_> {
  Watch { since, cadence: CADENCE, limit_secs: TIMEOUT_SECS }
}

/// The head watch of a check that queued two hours and passed clears the head.
async fn head_lands(shard: bool) {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, _, _) = head_task_verdict(root.path()).await;
  let remote = QueueRemote::new(&task_clone(root.path(), "outside"));
  let reads = queued_then_passing(&remote, "pull_request", shard);
  remote.script(&sha, reads);
  let since = seconds_ago(QUEUE_SECS + 100);
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch_from(&since))
    .await
    .expect("the gate reads the head");
  assert!(matches!(gate, HeadGate::Clear { .. }), "the queue time is not CI time");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_head_queued_for_two_hours_then_passing_lands() {
  head_lands(false).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_head_whose_shard_queued_for_two_hours_then_passing_lands() {
  head_lands(true).await;
}

/// The base watch of a base whose check queued two hours and passed settles.
async fn base_settles(shard: bool) {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, _, base, _) = head_task_verdict(root.path()).await;
  let remote = QueueRemote::new(&task_clone(root.path(), "outside"));
  let reads = queued_then_passing(&remote, "push", shard);
  remote.script(&base, reads);
  let since = seconds_ago(QUEUE_SECS + 100);
  let watch = watch_from(&since);
  let mut clock =
    WatchClock::start(watch.since, CADENCE.poll, watch.limit_secs).expect("the clock starts");
  let read =
    head_gate::await_base(&remote, &ctx, &base, &mut clock, watch).await.expect("the base is read");
  assert!(matches!(read, BaseRead::Settled(_)), "the queue time is not CI time");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_base_queued_for_two_hours_then_passing_settles() {
  base_settles(false).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_base_whose_shard_queued_for_two_hours_then_passing_settles() {
  base_settles(true).await;
}

/// The wait for main's concluded commit, whose tip queued two hours and then holds the head's failure, clears the head.
async fn main_concludes(shard: bool) {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let remote = QueueRemote::new(&task_clone(root.path(), "outside"));
  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let failing_main = red("rust-test", "push");
  remote.fails(&base, &failing_main, &["x"]);
  let mut reads = queued_then_passing(&remote, "push", shard);
  let done = reads.last_mut().expect("the reads end with the passing runs");
  *done
    .iter_mut()
    .find(|run| run.name == "rust-test" && run.event.as_deref() == Some("push"))
    .expect("the run") =
    ObservedRun { started_at: Some(SYNTHETIC_STARTED.to_string()), ..failing_main };
  remote.script(&base, reads);
  let since = seconds_ago(QUEUE_SECS + 100);
  let gate = head_gate::await_head(&remote, &ctx, &sha, watch_from(&since))
    .await
    .expect("the gate reads the head");
  assert!(
    matches!(gate, HeadGate::Clear { repairs: false }),
    "main holds the failure once it concludes"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_main_tip_queued_for_two_hours_then_concluding_judges_the_head() {
  main_concludes(false).await;
}

#[tokio::test]
#[ignore = "integration"]
async fn a_main_tip_whose_shard_queued_for_two_hours_then_concluding_judges_the_head() {
  main_concludes(true).await;
}

/// The runs of a check of `event` that started before the push and still runs.
fn still_running(event: &str) -> Vec<ObservedRun> {
  synthetic_runs(&[synthetic_run("rust-test", event, None)])
}

/// A check that runs past `TIMEOUT_SECS` ends the head watch, the base watch and the main walk.
#[tokio::test]
#[ignore = "integration"]
async fn a_check_that_runs_past_the_bound_ends_each_watch() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let since = seconds_ago(TIMEOUT_SECS + 100);
  let watch = watch_from(&since);

  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![still_running("pull_request")]);
  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  let HeadGate::Unsettled { not_started: false, named, .. } = gate else {
    panic!("the head times out")
  };
  assert!(named.contains("have not finished within 5400 s"), "{named}");

  remote.script(&base, vec![still_running("push")]);
  let mut clock =
    WatchClock::start(watch.since, CADENCE.poll, watch.limit_secs).expect("the clock starts");
  let read =
    head_gate::await_base(&remote, &ctx, &base, &mut clock, watch).await.expect("the base is read");
  assert!(matches!(read, BaseRead::Pending { .. }), "the base times out");

  let failing_head = red("rust-test", "pull_request");
  remote.fails(&sha, &failing_head, &["x"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing_head))]);
  let gate =
    head_gate::await_head(&remote, &ctx, &sha, watch).await.expect("the gate reads the head");
  let HeadGate::Unsettled { named, .. } = gate else { panic!("the main walk times out") };
  assert!(named.contains("have no comparison"), "{named}");
}
