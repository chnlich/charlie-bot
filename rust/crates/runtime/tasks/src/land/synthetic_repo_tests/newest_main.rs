//! The newest main commit that a verdict is judged against, on a busy main: origin's main gets a commit on every read
//! of a check run after the head and its parent are read, so the tip that a watch reads first keeps moving.

use super::*;

use super::super::expectation::expectation_at;
use super::super::main_verdict::{NewestMain, Reds, Verdict};
use super::super::watch_clock::WatchClock;

/// The time limit the watch has left in these tests, in seconds: a pinned tip that settles within it is read, and a
/// tip that does not ends the watch as `ci-timeout` after that long, so a failing test ends in about this time.
pub(super) const WATCH_LEFT_SECS: i64 = 30;

/// A remote whose origin's main gets a commit after each read of a check run, as a busy main does, except a read of a
/// `quiet` sha: the head and its parent are read before the watch first reads main's tip, and main is still then. The
/// reads are `inner`'s. `limit_second_read_of` names the sha whose second read the primary rate limit refuses, once.
/// `read_starts` keeps the sha and the start instant of each read, in order.
struct BusyMain<'a> {
  inner: &'a QueueRemote,
  outside: &'a Path,
  quiet: Vec<String>,
  reads: Mutex<HashMap<String, usize>>,
  read_starts: Mutex<Vec<(String, std::time::Instant)>>,
  limit_second_read_of: Option<String>,
}

impl<'a> BusyMain<'a> {
  fn new(inner: &'a QueueRemote, outside: &'a Path, quiet: &[&str]) -> Self {
    let quiet = quiet.iter().map(|sha| sha.to_string()).collect();
    BusyMain {
      inner,
      outside,
      quiet,
      reads: Mutex::new(HashMap::new()),
      read_starts: Mutex::new(Vec::new()),
      limit_second_read_of: None,
    }
  }
}

impl LandRemote for BusyMain<'_> {
  async fn observed_runs(&self, ctx: &TaskLanding, sha: &str) -> anyhow::Result<RunsRead> {
    self.read_starts.lock().expect("the read starts lock").push((sha.to_string(), std::time::Instant::now()));
    let read = {
      let mut reads = self.reads.lock().expect("the reads lock");
      let count = reads.entry(sha.to_string()).or_insert(0);
      *count += 1;
      *count
    };
    if read == 2 && self.limit_second_read_of.as_deref() == Some(sha) {
      self.inner.rate_limit_until(sha, epoch_now() + 1);
    }
    let runs = self.inner.observed_runs(ctx, sha).await?;
    if !self.quiet.iter().any(|quiet| quiet.as_str() == sha) {
      advance_main(self.outside).await;
    }
    Ok(runs)
  }

  async fn run_jobs(&self, ctx: &TaskLanding, jobs_url: &str) -> anyhow::Result<PagedRead> {
    self.inner.run_jobs(ctx, jobs_url).await
  }

  async fn rerun_job(&self, ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<()> {
    self.inner.rerun_job(ctx, run).await
  }

  async fn failing_tests(&self, ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<Option<JobFailures>> {
    self.inner.failing_tests(ctx, run).await
  }

  async fn failed_steps(&self, ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<Vec<String>> {
    self.inner.failed_steps(ctx, run).await
  }

  async fn close_task_prs(&self, ctx: &TaskLanding, published: &str, sha: &str) -> anyhow::Result<()> {
    self.inner.close_task_prs(ctx, published, sha).await
  }

  async fn ready_pr(&self, ctx: &TaskLanding, pr_url: &str) -> anyhow::Result<()> {
    self.inner.ready_pr(ctx, pr_url).await
  }

  async fn pr_text(&self, ctx: &TaskLanding, pr_url: &str) -> anyhow::Result<ResolvedPrText> {
    self.inner.pr_text(ctx, pr_url).await
  }
}

/// The scripted remote of a busy main: a commit that the script does not name is still running.
fn busy_remote(outside: &Path) -> QueueRemote {
  QueueRemote { ci_pending: true, ..QueueRemote::new(outside) }
}

/// The head of a busy-main test fails `rust-test` on push with `land::tests::breaks`, and its base is green. Returns
/// the failing run, which later commits hold or fix.
fn head_fails(remote: &QueueRemote, sha: &str, base: &str) -> ObservedRun {
  let failing = red("rust-test", "push");
  remote.fails(sha, &failing, &["land::tests::breaks"]);
  remote.script(sha, vec![synthetic_runs(std::slice::from_ref(&failing))]);
  remote.script(base, vec![synthetic_runs(&[])]);
  failing
}

/// Adds a commit after the head that is complete and still fails `failing`, as the head does; returns its sha.
async fn held_commit(remote: &QueueRemote, outside: &Path, failing: &ObservedRun) -> String {
  let held = advance_main(outside).await;
  remote.fails(&held, failing, &["land::tests::breaks"]);
  remote.script(&held, vec![synthetic_runs(std::slice::from_ref(failing))]);
  held
}

/// The record of a head written to main after `base`, pushed at `pushed_at`.
fn written_head(sha: &str, base: &str, pushed_at: String) -> LandingRecord {
  LandingRecord { pushed_at: Some(pushed_at), base_before: Some(base.to_string()), ..queue_record(701, sha) }
}

/// Observes the head of a busy main, which moves on each read.
async fn observe_busy(
  remote: &QueueRemote,
  outside: &Path,
  ctx: &TaskLanding,
  written: LandingRecord,
) -> LandingRecord {
  let base = written.base_before.as_deref().expect("the record names its base");
  let busy = BusyMain::new(remote, outside, &[written.sha.as_str(), base]);
  post_merge::observe(&busy, ctx, written.clone(), CADENCE).await.expect("the head observes")
}

/// A busy main whose tip is still running, with a complete clean commit below it: the watch settles on that commit, so
/// the landing is not ci-timeout. The landed record lists the head's failure that the commit repaired, and names that
/// commit, not the running tip.
#[tokio::test]
#[ignore = "integration"]
async fn a_running_tip_on_a_busy_main_settles_on_a_later_complete_clean_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  head_fails(&remote, &sha, &base);
  let clean = advance_main(&outside).await;
  remote.script(&clean, vec![synthetic_runs(&[])]);
  let tip = advance_main(&outside).await;
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = observe_busy(&remote, &outside, &ctx, written).await;
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  let repaired: Vec<String> = record.new_failures.iter().flatten().filter_map(|failure| failure.test.clone()).collect();
  assert_eq!(repaired, ["land::tests::breaks".to_string()], "{record:?}");
  let error = record.error.as_deref().unwrap_or_default();
  assert!(error.contains(&clean) && !error.contains(&tip), "{record:?}");
}

/// A busy main with no commit after the head complete at the first read: the watch waits on the tip it read first,
/// which completes clean, although each read lands a newer commit.
#[tokio::test]
#[ignore = "integration"]
async fn a_busy_main_settles_on_the_tip_it_first_read_although_newer_commits_land() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  head_fails(&remote, &sha, &base);
  let tip = advance_main(&outside).await;
  remote.script(&tip, vec![pending_runs(), synthetic_runs(&[])]);
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = observe_busy(&remote, &outside, &ctx, written).await;
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// The newest complete commit after the head still holds the failure, so the watch waits on the tip it first read, and
/// the tip fixes the failure: the failure is cleared once the tip completes.
#[tokio::test]
#[ignore = "integration"]
async fn a_complete_commit_that_still_holds_the_failure_is_cleared_by_the_tip_that_fixes_it() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  let failing = head_fails(&remote, &sha, &base);
  held_commit(&remote, &outside, &failing).await;
  let tip = advance_main(&outside).await;
  remote.script(&tip, vec![pending_runs(), synthetic_runs(&[])]);
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = observe_busy(&remote, &outside, &ctx, written).await;
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// The same as the test above, but the tip still holds the failure too: a failure that both still hold counts against
/// the head.
#[tokio::test]
#[ignore = "integration"]
async fn a_failure_that_the_newest_commit_and_the_tip_both_hold_counts_against_the_head() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  let failing = head_fails(&remote, &sha, &base);
  held_commit(&remote, &outside, &failing).await;
  let tip = advance_main(&outside).await;
  remote.fails(&tip, &failing, &["land::tests::breaks"]);
  remote.script(&tip, vec![pending_runs(), synthetic_runs(std::slice::from_ref(&failing))]);
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = observe_busy(&remote, &outside, &ctx, written).await;
  assert_eq!(record.state, STATE_CI_FAILED, "{:?}", record.error);
}

/// A commit whose check was cancelled is not complete: it clears nothing, and the watch passes it by for the complete
/// clean commit below it, which clears the failure at once.
#[tokio::test]
#[ignore = "integration"]
async fn a_cancelled_commit_is_passed_by_for_the_complete_commit_below_it() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  head_fails(&remote, &sha, &base);
  let clean = advance_main(&outside).await;
  remote.script(&clean, vec![synthetic_runs(&[])]);
  let cancelled = advance_main(&outside).await;
  let run = synthetic_run("rust-test", "push", Some("cancelled"));
  remote.script(&cancelled, vec![synthetic_runs(std::slice::from_ref(&run))]);
  advance_main(&outside).await;
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = observe_busy(&remote, &outside, &ctx, written).await;
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// A one-shot read settles from a complete later commit while the tip still runs.
#[tokio::test]
#[ignore = "integration"]
async fn a_one_shot_read_settles_from_a_complete_later_commit_while_the_tip_runs() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  head_fails(&remote, &sha, &base);
  let clean = advance_main(&outside).await;
  remote.script(&clean, vec![synthetic_runs(&[])]);
  advance_main(&outside).await;
  let record = LandingRecord { base_before: Some(base), ..queue_record(701, &sha) };
  let verdict = post_merge::record_verdict(&remote, &ctx, &record).await.expect("the record reads back");
  assert!(verdict.new.is_empty(), "{:?}", named_failures(&verdict));
}

/// A one-shot read with no complete commit after the head returns pending, and names the tip it waits for.
#[tokio::test]
#[ignore = "integration"]
async fn a_one_shot_read_with_no_complete_later_commit_names_the_tip_it_waits_for() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  head_fails(&remote, &sha, &base);
  let tip = advance_main(&outside).await;
  let record = LandingRecord { base_before: Some(base), ..queue_record(701, &sha) };
  let error = post_merge::record_verdict(&remote, &ctx, &record).await.err().expect("the tip still runs");
  assert!(format!("{error:#}").contains(&tip), "{error:#}");
}

/// The primary rate limit refuses the pinned tip's second read, and the pass that the reset restarts keeps the tip it
/// pinned: the watch settles on that tip, although origin's main has moved on.
#[tokio::test]
#[ignore = "integration"]
async fn a_pinned_tip_survives_a_rate_limited_read_and_the_restarted_pass() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = busy_remote(&outside);
  head_fails(&remote, &sha, &base);
  let tip = advance_main(&outside).await;
  remote.script(&tip, vec![pending_runs(), pending_runs(), synthetic_runs(&[])]);
  let quiet = [sha.as_str(), base.as_str()];
  let busy = BusyMain { limit_second_read_of: Some(tip.clone()), ..BusyMain::new(&remote, &outside, &quiet) };
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = post_merge::observe(&busy, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
}

/// The pinned tip's push check is replaced by a later push before it starts, so the tip holds no verdict. The watch moves
/// to the commit that replaced it, which origin's busy main makes, and settles on that commit: the head's failure is
/// judged there and is repaired, instead of the watch ending as `ci-timeout` on the replaced run.
#[tokio::test]
#[ignore = "integration"]
async fn a_pinned_tip_whose_check_a_later_push_replaces_moves_the_watch_to_that_commit() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  head_fails(&remote, &sha, &base);
  let tip = advance_main(&outside).await;
  let replaced =
    ObservedRun { run_conclusion: Some("cancelled".to_string()), ..synthetic_run("rust-test", "push", None) };
  remote.script(&tip, vec![pending_runs(), synthetic_runs(&[replaced])]);
  let quiet = [sha.as_str(), base.as_str()];
  let busy = BusyMain::new(&remote, &outside, &quiet);
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = post_merge::observe(&busy, &ctx, written, CADENCE).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  let repaired: Vec<String> = record.new_failures.iter().flatten().filter_map(|failure| failure.test.clone()).collect();
  assert_eq!(repaired, ["land::tests::breaks".to_string()], "{record:?}");
  assert!(!record.error.as_deref().unwrap_or_default().contains(&tip), "{record:?}");
}

/// The pinned tip's push check is replaced, as in the test above, and the watch reads the commit that replaced it only
/// after one `check_poll` has passed since the round that found the replacement began. The record still lands on that
/// commit's verdict, and does not end as `ci-timeout`. The production `check_poll` is 30 s; this test shortens it to one
/// second, since a 30 s wait would make the test half a minute long.
#[tokio::test]
#[ignore = "integration"]
async fn a_replaced_tip_is_read_again_one_check_poll_after_the_round_that_found_it() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, base, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  head_fails(&remote, &sha, &base);
  let tip = advance_main(&outside).await;
  let replaced =
    ObservedRun { run_conclusion: Some("cancelled".to_string()), ..synthetic_run("rust-test", "push", None) };
  remote.script(&tip, vec![pending_runs(), synthetic_runs(&[replaced])]);
  let quiet = [sha.as_str(), base.as_str()];
  let busy = BusyMain::new(&remote, &outside, &quiet);
  let check_poll = Duration::from_secs(1);
  let cadence = Cadence { check_poll, ..CADENCE };
  let written = written_head(&sha, &base, seconds_ago(TIMEOUT_SECS - WATCH_LEFT_SECS));
  let record = post_merge::observe(&busy, &ctx, written, cadence).await.expect("the head observes");
  assert_eq!(record.state, STATE_LANDED, "{:?}", record.error);
  let repaired: Vec<String> = record.new_failures.iter().flatten().filter_map(|failure| failure.test.clone()).collect();
  assert_eq!(repaired, ["land::tests::breaks".to_string()], "{record:?}");
  let reads = busy.read_starts.into_inner().expect("the read starts lock");
  let replaced_at = reads.iter().rev().find(|(read, _)| *read == tip).expect("the tip was read").1;
  let moved_at = reads
    .iter()
    .find(|(read, at)| *read != tip && *at > replaced_at)
    .expect("the watch read the commit that replaced the tip")
    .1;
  let waited = moved_at.duration_since(replaced_at);
  assert!(
    waited + Duration::from_millis(10) >= check_poll,
    "the commit that replaced the tip was read {waited:?} after the tip, but the round waits {check_poll:?}"
  );
}

/// The main commit that clears the head's verdict ran its push check after the push, with its job queued before it
/// started. The watch's CI clock leaves that queue time out while it reads the commit, so the clock counts the wait
/// as queue time and not as CI time.
#[tokio::test]
#[ignore = "integration"]
async fn a_clearing_main_commits_queue_time_is_left_out_of_the_ci_clock() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, _, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![synthetic_runs(&[])]);
  let later = advance_main(&outside).await;
  let queued_then_ran =
    ObservedRun { started_at: Some(seconds_ago(800)), ..synthetic_run("rust-test", "push", Some("success")) };
  remote.job_created("rust-test", &seconds_ago(900));
  remote.script(&later, vec![synthetic_runs(&[queued_then_ran])]);
  let expectation = expectation_at(&ctx, &sha).await.expect("the head's expectation reads");
  let mut clock = WatchClock::start(&seconds_ago(1000), CADENCE.poll).expect("the clock starts");
  let clears = |_current: Option<(&str, &Reds)>| Verdict {
    new: Vec::new(),
    ignored: Vec::new(),
    repaired: Vec::new(),
    main: None,
  };
  let mut pinned = None;
  let outcome =
    main_verdict::newest_main(&remote, &ctx, &expectation, &sha, &clears, &mut pinned, Some((&mut clock, CADENCE)))
      .await
      .expect("the head is judged");
  assert!(matches!(outcome, NewestMain::Judged(_)), "the cleared head is judged on main's commit");
  assert!(clock.ci_elapsed() < 950, "the 100 s of queue time is left out: {}", clock.ci_elapsed());
}

/// A commit that a clearing walk passes over, while it still waits for its runner, leaves its queue time out of the CI
/// clock only up to the read that saw it queued. The walk settles on the commit after it, and no later read sees the
/// queued commit again, so the time after that read counts: the clock keeps moving rather than freezing.
#[tokio::test]
#[ignore = "integration"]
async fn a_passed_over_commits_queue_time_counts_after_the_read_that_saw_it_queued() {
  let root = tempfile::tempdir().expect("temporary directory is available");
  let (_, ctx, sha, _, _) = head_task_verdict(root.path()).await;
  let outside = task_clone(root.path(), "outside");
  let remote = QueueRemote::new(&outside);
  remote.script(&sha, vec![synthetic_runs(&[])]);
  let concluded = advance_main(&outside).await;
  remote.script(&concluded, vec![synthetic_runs(&[synthetic_run("rust-test", "push", Some("success"))])]);
  let queued_later = advance_main(&outside).await;
  let queued =
    ObservedRun { queued: true, started_at: Some(seconds_ago(100)), ..synthetic_run("rust-test", "push", None) };
  remote.script(&queued_later, vec![synthetic_runs(&[queued])]);
  let expectation = expectation_at(&ctx, &sha).await.expect("the head's expectation reads");
  let mut clock = WatchClock::start(&seconds_ago(1000), CADENCE.poll).expect("the clock starts");
  let clears = |_current: Option<(&str, &Reds)>| Verdict {
    new: Vec::new(),
    ignored: Vec::new(),
    repaired: Vec::new(),
    main: None,
  };
  let mut pinned = None;
  let outcome =
    main_verdict::newest_main(&remote, &ctx, &expectation, &sha, &clears, &mut pinned, Some((&mut clock, CADENCE)))
      .await
      .expect("the head is judged");
  assert!(matches!(outcome, NewestMain::Judged(_)), "the head is judged on the concluded commit");
  let now = time::OffsetDateTime::now_utc();
  let after = now + time::Duration::seconds(600);
  assert_eq!(
    clock.ci_elapsed_at(after) - clock.ci_elapsed_at(now),
    600,
    "the 600 s after the read that saw the queued commit count as CI time"
  );
}
