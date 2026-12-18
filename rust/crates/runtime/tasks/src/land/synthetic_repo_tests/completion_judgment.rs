//! The completion's re-read of a record whose CI watch ended before the CI settled (`completion_reread`): a commit that
//! main holds, whose checks have concluded now, lands or fails; one that still runs keeps one wake; one past the
//! counted timeout ends `ci-timeout`, and a required check with no run past the not-started bound ends
//! `ci-not-started`.

use charliebot_agents::foreground::session_cgroup_dir;

use super::super::ci_gate::NOT_STARTED_SECS;
use super::super::completion_reread::PENDING_REREAD_SECS;
use super::super::delivery;
use super::super::rate_reread;
use super::super::standing;
use super::*;

/// The record that a watch of `sha` left as `state` after the push of `sha` onto `base`, with main holding `sha`.
fn watch_ended(sha: &str, base: &str, state: &str) -> LandingRecord {
  LandingRecord { state: state.to_string(), ..unobserved_write(sha, base) }
}

/// A review run that ends after its watch wrote `ci-not-started` lands the record once the checks went green, and the
/// delivery of the work is clear.
#[tokio::test]
#[ignore = "integration"]
async fn a_completed_review_lands_a_record_whose_checks_went_green_after_the_watch_ended() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  let record = watch_ended(&sha, &base, STATE_CI_NOT_STARTED);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let standing =
    standing::settle_completed(&remote, &ctx, record, None).await.expect("the completion reads the record");
  assert_eq!(standing.record.state, STATE_LANDED, "{:?}", standing.record.error);
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record exists");
  assert_eq!(stored.state, STATE_LANDED, "the read is stored");
  let delivery = delivery::check(&remote, Some(&ctx), &ctx.repo_path, &ctx.base_branch, Some(&standing.record), &sha)
    .await
    .expect("the delivery checks the landed record");
  assert!(matches!(delivery, delivery::Delivery::Clear { .. }), "a landed commit with green checks is delivered");
}

/// A review run that ends after its watch wrote `ci-timeout`, on a commit whose check now fails, makes the record
/// `ci-failed` with the new failure, and the delivery is refused for it.
#[tokio::test]
#[ignore = "integration"]
async fn a_completed_review_fails_a_record_whose_check_went_red_after_the_watch_ended() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  let failing = red("rust-test", "push");
  remote.fails(&sha, &failing, &["land::tests::breaks"]);
  remote.script(&sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  land_scripted(&home, &ctx, &sha, &remote).await;
  let record = watch_ended(&sha, &base, STATE_CI_TIMEOUT);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let standing =
    standing::settle_completed(&remote, &ctx, record, None).await.expect("the completion reads the record");
  assert_eq!(standing.record.state, STATE_CI_FAILED, "{:?}", standing.record.error);
  assert!(standing.record.new_failures.as_ref().is_some_and(|new| !new.is_empty()), "the new failure is named");
  let delivery = delivery::check(&remote, Some(&ctx), &ctx.repo_path, &ctx.base_branch, Some(&standing.record), &sha)
    .await
    .expect("the delivery checks the failed record");
  assert!(matches!(delivery, delivery::Delivery::Refused { .. }), "a new failure refuses the delivery");
}

/// A review run whose checks still run keeps the record `waiting` with one wake that observes the commit again after
/// `PENDING_REREAD_SECS`, so the completion sends no report while CI runs. The wake starts in the session cgroup, though
/// the test's environment names none.
#[tokio::test]
#[ignore = "integration"]
async fn a_completed_review_waits_with_one_wake_while_a_check_still_runs() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  remote.script(&sha, vec![synthetic_runs(&[synthetic_run("rust-test", "push", None)])]);
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let record = watch_ended(&sha, &base, STATE_CI_TIMEOUT);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let standing =
    standing::settle_completed(&remote, &ctx, record, None).await.expect("the completion reads the record");
  assert_eq!(standing.record.state, STATE_WAITING, "{:?}", standing.record.error);
  let calls = registrations(&log);
  assert_eq!(calls.len(), 1, "one re-read is registered: {calls:?}");
  assert!(calls[0].contains(&format!("land queue run --sha {sha}")), "{}", calls[0]);
  assert!(calls[0].contains(&format!("sleep {PENDING_REREAD_SECS};")), "{}", calls[0]);
  assert_eq!(
    placed_cgroups(&home, SESSION_VERDICT),
    vec![session_cgroup_dir(&ctx.session_cgroup.base_dir, SESSION_VERDICT)],
    "the wake starts in the session cgroup"
  );
}

/// A landed commit whose one-shot read the rate limit refuses is held `waiting` with one re-read, when the reset is
/// within the allowance. The hold is the call `delivery.rs` makes on a server-side read, and its re-read starts in the
/// session cgroup, though the test's environment names none.
#[tokio::test]
#[ignore = "integration"]
async fn a_rate_limited_read_of_a_landed_commit_holds_one_wake_in_the_session_cgroup() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let record = watch_ended(&sha, &base, STATE_CI_TIMEOUT);
  let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 600;
  let limited = RateLimited::new(format!("the checks of {sha}"), reset).expect("the reset is a valid time");

  let held = rate_reread::hold(&ctx, record, &limited, false).await.expect("the hold registers its re-read");
  assert_eq!(held.record.state, STATE_WAITING, "{}", held.note);
  let calls = registrations(&log);
  assert_eq!(calls.len(), 1, "one re-read is registered: {calls:?}");
  assert!(calls[0].contains(&format!("land queue run --sha {sha}")), "{}", calls[0]);
  assert_eq!(
    placed_cgroups(&home, SESSION_VERDICT),
    vec![session_cgroup_dir(&ctx.session_cgroup.base_dir, SESSION_VERDICT)],
    "the re-read starts in the session cgroup"
  );
}

/// A check that still runs past the timeout, counted from the push, leaves the record in the state the watch gave it,
/// with no wake: the wait is bounded by the counted timeout, as the watch's is.
#[tokio::test]
#[ignore = "integration"]
async fn a_completed_review_stops_waiting_past_the_counted_timeout() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  remote.script(&sha, vec![synthetic_runs(&[synthetic_run("rust-test", "push", None)])]);
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let pushed = time::OffsetDateTime::now_utc() - time::Duration::seconds(TIMEOUT_SECS + 60);
  let pushed_at = pushed.format(&time::format_description::well_known::Rfc3339).expect("the push time formats");
  let record = LandingRecord { pushed_at: Some(pushed_at), ..watch_ended(&sha, &base, STATE_CI_TIMEOUT) };
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let standing =
    standing::settle_completed(&remote, &ctx, record, None).await.expect("the completion reads the record");
  assert_eq!(standing.record.state, STATE_CI_TIMEOUT, "the wait is over: {:?}", standing.record.error);
  assert!(registrations(&log).is_empty(), "no wake is registered past the bound");
}

/// A re-read whose head is green but whose reference commit still runs ends `ci-timeout` past the
/// counted timeout, and its error names that commit: the head's own checks hold no wait, so the
/// error must not name none.
#[tokio::test]
#[ignore = "integration"]
async fn a_completed_review_past_the_timeout_names_the_commit_it_waits_on() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  remote.script(&base, vec![pending_runs()]);
  let record = pushed_record(&sha, &base, STATE_CI_TIMEOUT, TIMEOUT_SECS + 60);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let standing =
    standing::settle_completed(&remote, &ctx, record, None).await.expect("the completion reads the record");
  assert_eq!(standing.record.state, STATE_CI_TIMEOUT, "{:?}", standing.record.error);
  let error = standing.record.error.unwrap_or_default();
  assert!(error.contains(&format!("the CI of {base} is still running")), "{error}");
}

/// The record of `sha` in `state`, whose push reached main on `base` `ago` seconds back.
fn pushed_record(sha: &str, base: &str, state: &str, ago: i64) -> LandingRecord {
  let pushed = time::OffsetDateTime::now_utc() - time::Duration::seconds(ago);
  let pushed_at = pushed.format(&time::format_description::well_known::Rfc3339).expect("the push time formats");
  LandingRecord { pushed_at: Some(pushed_at), ..watch_ended(sha, base, state) }
}

/// The `rust-test (push)` check of the record's commit, still queued for a runner since the record's push. GitHub sets
/// the `started_at` of a queued check to its queue time, so the queue time is left out of the counted bound.
fn queued_since_push(record: &LandingRecord) -> ObservedRun {
  let pushed_at = record.pushed_at.as_deref().expect("the record names its push time");
  ObservedRun { queued: true, started_at: Some(pushed_at.to_string()), ..synthetic_run("rust-test", "push", None) }
}

/// A wake of a record whose write reached main reads the CI once. A check that has waited for a runner since a push
/// past the timeout in wall time keeps the record waiting with the next wake: the queue time is left out of the counted
/// bound, so the watch's `ci-timeout` does not end the wait.
#[tokio::test]
#[ignore = "integration"]
async fn a_wake_keeps_waiting_on_a_queued_check_past_the_watch_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let record = pushed_record(&sha, &base, STATE_WAITING, TIMEOUT_SECS + 1000);
  remote.script(&sha, vec![synthetic_runs(&[queued_since_push(&record)])]);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let record = standing::wake_reread(&remote, &ctx, record).await.expect("the wake reads the record");
  assert_eq!(record.state, STATE_WAITING, "{:?}", record.error);
  let calls = registrations(&log);
  assert_eq!(calls.len(), 1, "the next wake is registered: {calls:?}");
}

/// A wake of a record pushed inside the not-started bound, whose required check has no workflow run yet, keeps the
/// record waiting with the next wake: GitHub may still create the run, as the landing's own watch allows.
#[tokio::test]
#[ignore = "integration"]
async fn a_wake_keeps_waiting_on_a_check_with_no_run_inside_the_not_started_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  remote.script(&sha, vec![Vec::new()]);
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let record = pushed_record(&sha, &base, STATE_WAITING, 60);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let record = standing::wake_reread(&remote, &ctx, record).await.expect("the wake reads the record");
  assert_eq!(record.state, STATE_WAITING, "{:?}", record.error);
  assert_eq!(registrations(&log).len(), 1, "the next wake is registered");
}

/// A wake of a record pushed past the not-started bound, whose required check still has no workflow run, ends the
/// record `ci-not-started` with no next wake: no run is coming for that check.
#[tokio::test]
#[ignore = "integration"]
async fn a_wake_ends_ci_not_started_for_a_check_with_no_run_past_the_not_started_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  remote.script(&sha, vec![Vec::new()]);
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let record = pushed_record(&sha, &base, STATE_WAITING, NOT_STARTED_SECS + 100);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let record = standing::wake_reread(&remote, &ctx, record).await.expect("the wake reads the record");
  assert_eq!(record.state, STATE_CI_NOT_STARTED, "{:?}", record.error);
  assert!(registrations(&log).is_empty(), "a record that ends registers no wake");
}

/// A wake whose check went green past the watch's CI bound, within the wake bound, lands the record.
#[tokio::test]
#[ignore = "integration"]
async fn a_wake_lands_a_queued_check_that_went_green_past_the_watch_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, ctx, sha, base, _work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  let record = pushed_record(&sha, &base, STATE_WAITING, TIMEOUT_SECS + 1000);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let record = standing::wake_reread(&remote, &ctx, record).await.expect("the wake reads the record");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  let stored = read_landing_record(&ctx.session_dir).expect("the record reads").expect("the record exists");
  assert_eq!(stored.state, STATE_LANDED, "the wake's read is stored");
}

/// A wake that runs its queued command still finds its own wake pending: a trigger stays pending until its command exits.
/// The next re-read is registered anyway, so the chain of wakes keeps waiting while the check runs.
#[tokio::test]
#[ignore = "integration"]
async fn a_wake_registers_the_next_re_read_while_its_own_wake_is_still_pending() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let running = layout::triggers_dir(&ctx.session_dir).join("wake-running.json");
  let message = land_queue::landing_wake_message(&sha);
  fs::write(&running, format!(r#"{{"id":"wake-running","message":"{message}","status":"pending"}}"#))
    .expect("the running wake is written");
  let record = pushed_record(&sha, &base, STATE_WAITING, TIMEOUT_SECS + 1000);
  remote.script(&sha, vec![synthetic_runs(&[queued_since_push(&record)])]);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let record = standing::wake_reread(&remote, &ctx, record).await.expect("the wake reads the record");
  assert_eq!(record.state, STATE_WAITING, "{:?}", record.error);
  let calls = registrations(&log);
  assert_eq!(calls.len(), 1, "the next wake is registered beside the running one: {calls:?}");
}

/// A wake that finds a required check with no run, inside the not-started bound, sleeps to that bound and no longer: the
/// read that follows ends the record `ci-not-started` within the bound.
#[tokio::test]
#[ignore = "integration"]
async fn a_wake_for_a_check_with_no_run_reads_again_at_the_not_started_bound() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (home, mut ctx, sha, base, work) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  land_scripted(&home, &ctx, &sha, &remote).await;
  remote.script(&sha, vec![Vec::new()]);
  let (owner, log) = stub_owner(&home, &work, SESSION_VERDICT);
  ctx.queue_program = owner.program.clone();
  let record = pushed_record(&sha, &base, STATE_WAITING, NOT_STARTED_SECS - 50);
  write_landing_record(&ctx.session_dir, &record).expect("the record is written");

  let record = standing::wake_reread(&remote, &ctx, record).await.expect("the wake reads the record");
  assert_eq!(record.state, STATE_WAITING, "{:?}", record.error);
  let calls = registrations(&log);
  assert_eq!(calls.len(), 1, "one wake is registered: {calls:?}");
  let sleep = calls[0].split("sleep ").nth(1).and_then(|rest| rest.split(';').next()).expect("the command sleeps");
  let wait: i64 = sleep.trim().parse().expect("the sleep is whole seconds");
  assert!(wait <= 51, "the wake reads at the not-started bound, not after {PENDING_REREAD_SECS} s: {calls:?}");
}
