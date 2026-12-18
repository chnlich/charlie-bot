//! The CI verdict of a landing that writes main first.
//!
//! A queued landing pushes the reviewed commit to main, releases the turn, and then observes the commit's CI here. In a
//! repository with `dev/required-checks.txt`, the observation waits until each required check has a push run on the
//! commit and every run still going has concluded. After a merge no pull request run can still arrive, so the watch
//! does not wait for one; a check that runs only on pull requests and has no live run is recorded as `not-run`
//! (`Expectation::with_not_run`). It judges the red runs with `main_verdict`: a failure counts against the commit only
//! when its reference commit (`replaced::reference`, the newest commit before the landing's group that no check
//! replaced, once its checks settle) does not fail the same test with the same detail, and the newest main commit still
//! does (`main_verdict::newest_main`). The first main commit after the head whose runs have concluded settles the
//! verdict when it clears the failures; otherwise the tip of main is pinned and waited for within the land watch time
//! limit.
//!
//! A repository without that list is observed through the checks that GitHub reports for the commit
//! (`observe_reported`), by the rules that `reported_head` gives the queue's gate. The newest run of each check decides
//! the commit, so a failed check records `ci-failed` at once: the reference and newest-main reads above do not apply to
//! it.
//!
//! A check that GitHub replaced before it started has no verdict on its commit, in either repository. The record waits
//! for the run of the first later commit of main whose run of the check was not replaced
//! (`replaced::settle_checks`, which the listed and the reported watch share), names that run in `error`, and does not
//! count a failure of that run against the replaced commit: the later commit's own landing judges it. A repository
//! without the list reads main for a replaced check alone.
//!
//! A rate limit on a read is waited out to its reset, and the time it holds the reads is not counted against that limit
//! (`watch_clock`). A limit past the watch's allowance ends the watch as `ci-timeout`, with the commit named as merged.
//! The time that a required check waits for a runner is not counted either, and it has its own bound: past
//! `ci_gate::QUEUE_WAIT`, while a check still waits, the watch ends as `ci-timeout`, with the checks named that never
//! got a runner.
//!
//! A reference that is the chain's previous write inherits nothing (`inherits_from`). The landing is `ci-failed` when a
//! failure counts and `landed` otherwise. A `landed` record lists in `new_failures` the failures that its newest main
//! commit repaired, and names that commit in `error` (`main_verdict::with_verdict`). `new_failures` and the delivery
//! read the same judgment back from GitHub (`record_verdict`), so a landing record never stores a second copy of it.
//!
//! A check that does not start or does not finish within its bound ends the watch as `ci-not-started` or `ci-timeout`,
//! and the record's `error` names that check (`bound_end`).

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use charliebot_core::text_repr::string_field;
use serde_json::Value;

use super::ci_gate::{self, Expectation, NOT_STARTED_SECS, ObservedRun, PagedRead, TIMEOUT_SECS, read_paged};
use super::expectation::{expectation_at, has_required_checks};
use super::junit::{self, JobFailures};
use super::main_verdict::{self, NewestMain, Reds, Verdict, Watch};
use super::record::{
  LandingRecord, QueueEnd, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT, STATE_LANDED, STATE_LANDING_ERROR, STATE_WAITING,
  read_landing_record, write_queued_record,
};
use super::replaced::{self, Reference, Settle, Tester};
use super::reported_head::{self, ReplacedRuns, ReportedGate};
use super::shared::{LandRemote, TaskLanding};
use super::time_limit;
use super::watch_clock::{self, QueueExpired, RateLimited, WatchClock};
use crate::github_api::{EtagCache, GhOutput, RestOutcome, rest_get, run_gh};
use crate::land_queue::Cadence;

/// The artifact that a job uploads its JUnit report as: the job's name and this suffix.
const JUNIT_SUFFIX: &str = "-junit";

/// Observes the CI of the commit that a queued landing has just written to main, and returns the landing record it
/// ends with: `landed`, `ci-failed`, `ci-not-started` or `ci-timeout`. `written` is the record the write left:
/// `waiting`, with `sha`, `base_before` and `pushed_at` set. The bounds count from `pushed_at`, less the time that a
/// rate limit held the reads and the time that a required check waited for a runner. A read that a rate limit refuses
/// is waited out to its reset, and the pass is made again; past the watch's allowance the watch ends as `ci-timeout`,
/// with the commit named as merged. Queued time past `QUEUE_WAIT`, while a check still waits, ends the watch as
/// `ci-timeout` too.
pub(crate) async fn observe<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  written: LandingRecord,
  cadence: Cadence,
) -> anyhow::Result<LandingRecord> {
  let sha = written.sha.clone();
  let pushed_at = written.pushed_at.clone().context("a record written to main names no push time")?;
  if !has_required_checks(&ctx.worktree, &sha).await? {
    return observe_reported(remote, ctx, written, &pushed_at, cadence).await;
  }
  let mut clock = WatchClock::start(&pushed_at, cadence.poll)?;
  let mut last = Vec::new();
  let mut pinned = None;
  loop {
    match observe_pass(remote, ctx, written.clone(), cadence, &mut clock, &mut last, &mut pinned).await {
      Ok(record) => return Ok(record),
      Err(error) => {
        let error = match error.downcast::<QueueExpired>() {
          Ok(expired) => return Ok(ci_timeout_end(written, &sha, &expired.to_string(), &last)),
          Err(error) => error,
        };
        let limited = error.downcast::<RateLimited>()?;
        if !clock.wait_out(limited.reset).await {
          return Ok(ci_timeout_end(written, &sha, &watch_clock::reason(&limited), &last));
        }
      }
    }
  }
}

/// The observation of a commit in a repository without the required-checks list. The checks that GitHub reports for the
/// commit decide it, by the rules that `reported_head` gives the queue's gate. Main is read only to settle a check that
/// GitHub replaced before it started, as the listed watch settles it: a failed check records `ci-failed` with its
/// failures, and an unsettled one ends on the same bound as a listed watch.
async fn observe_reported<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  written: LandingRecord,
  pushed_at: &str,
  cadence: Cadence,
) -> anyhow::Result<LandingRecord> {
  let sha = written.sha.clone();
  let watch = Watch { since: pushed_at, cadence, limit_secs: TIMEOUT_SECS };
  Ok(match reported_head::await_reported(remote, ctx, &sha, watch, ReplacedRuns::Settle).await? {
    ReportedGate::Clear { runs, testers } | ReportedGate::Failed { runs, testers, .. } => {
      let verdict = Verdict { new: reported_head::failures(&runs), ..Default::default() };
      judged_record(written, &runs, &testers, &verdict)
    }
    ReportedGate::Unsettled { runs, not_started, named } => {
      let state = if not_started { STATE_CI_NOT_STARTED } else { STATE_CI_TIMEOUT };
      bound_end(written, &sha, state, &named, &runs)
    }
  })
}

/// One pass of the observation, read from its start: the head's checks and the verdict runs of its replaced checks
/// until both settle, each read again on every round, then the reference commit's runs, then the verdict. Each read of
/// a pass is pure, so a pass that a rate limit refuses is made again. `last` keeps the head's check rows as the latest
/// pass read them. `pinned` is the main tip that the watch waits for, once it has read one.
async fn observe_pass<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  written: LandingRecord,
  cadence: Cadence,
  clock: &mut WatchClock,
  last: &mut Vec<ObservedRun>,
  pinned: &mut Option<String>,
) -> anyhow::Result<LandingRecord> {
  let sha = written.sha.clone();
  let base = written.base_before.clone().context("a record written to main names no base before the write")?;
  let expectation = expectation_at(ctx, &sha).await?;
  // Each round reads the head's runs again, so a replaced run that GitHub restarts is judged on its newest attempt, and
  // a head whose checks run again waits for them.
  let (head, testers) = loop {
    let round = tokio::time::Instant::now();
    let observed = watch_clock::runs_of(remote.observed_runs(ctx, &sha).await?, &sha)?;
    let runs = expectation.with_not_run(&observed);
    *last = runs.clone();
    clock.note(|url| async move { remote.run_jobs(ctx, &url).await }, &expectation, &sha, &observed).await?;
    let missing = expectation.missing(&runs);
    if missing.is_empty() && !expectation.running(&runs) {
      match replaced::settle(remote, ctx, &sha, &expectation, &runs).await? {
        Settle::Settled(testers) => break (runs, testers),
        Settle::Waiting { pending, waiting_on } => {
          if let Some((commit, commit_runs)) = waiting_on {
            clock
              .note(|url| async move { remote.run_jobs(ctx, &url).await }, &expectation, &commit, &commit_runs)
              .await?;
          }
          if clock.ci_elapsed() > TIMEOUT_SECS {
            let reason = format!("the verdict of its replaced checks is not settled: {}", pending.join(", "));
            return Ok(ci_timeout_end(written, &sha, &reason, &runs));
          }
        }
      }
    } else {
      if !missing.is_empty() && clock.ci_elapsed() > NOT_STARTED_SECS {
        let reason =
          format!("these checks have not started {NOT_STARTED_SECS} counted s after the push: {}", missing.join(", "));
        return Ok(bound_end(written, &sha, STATE_CI_NOT_STARTED, &reason, &runs));
      }
      if clock.ci_elapsed() > TIMEOUT_SECS {
        let reason = format!(
          "these checks have not concluded {TIMEOUT_SECS} counted s after the push: {}",
          expectation.awaited(&runs).join(", ")
        );
        return Ok(bound_end(written, &sha, STATE_CI_TIMEOUT, &reason, &runs));
      }
    }
    watch_clock::sleep_to_next_check(cadence.check_poll, round).await;
  };
  let (reference, reference_runs) = loop {
    let round = tokio::time::Instant::now();
    match replaced::reference(remote, ctx, &base, &expectation).await? {
      Reference::Settled { commit, runs } => break (commit, runs),
      Reference::Running { commit, runs } => {
        clock.note(|url| async move { remote.run_jobs(ctx, &url).await }, &expectation, &commit, &runs).await?;
        if clock.ci_elapsed() > TIMEOUT_SECS {
          let reason = format!(
            "the checks of the reference commit {commit} have not concluded {TIMEOUT_SECS} counted s after the push: {}",
            expectation.unconcluded(&runs).join(", ")
          );
          return Ok(bound_end(written, &sha, STATE_CI_TIMEOUT, &reason, &head));
        }
        watch_clock::sleep_to_next_check(cadence.check_poll, round).await;
      }
    }
  };
  let inherits = inherits_from(&written, reference.as_deref());
  let findings = main_verdict::findings(remote, ctx, &expectation, &head).await?;
  let parent_reds = inherited_reds(remote, ctx, &expectation, &reference_runs, inherits).await?;
  let against_parent = main_verdict::classify(&findings, &parent_reds, inherits, None);
  if against_parent.new.is_empty() {
    log_ignored(&sha, &against_parent);
    return Ok(judged_record(written, &head, &testers, &against_parent));
  }
  let judge = |current: Option<(&str, &Reds)>| main_verdict::classify(&findings, &parent_reds, inherits, current);
  let verdict =
    match main_verdict::newest_main(remote, ctx, &expectation, &sha, &judge, pinned, Some((&mut *clock, cadence)))
      .await?
    {
      NewestMain::Judged(verdict) => verdict,
      NewestMain::Pending { tip, pending, .. } => {
        let error = format!("the CI of main's tip {tip} is still running: {}", pending.join(", "));
        return Ok(LandingRecord { error: Some(error), ..with_checks(written, STATE_CI_TIMEOUT, &head) });
      }
    };
  log_ignored(&sha, &verdict);
  Ok(judged_record(written, &head, &testers, &verdict))
}

/// The landed record of a judged read: the check rows of `head` with each replaced check's verdict run, the verdict's
/// failures, and a note that names each replaced check's run. The landing's watch and the completion's read both write
/// their judged record here.
pub(super) fn judged_record(
  template: LandingRecord,
  head: &[ObservedRun],
  testers: &[Tester],
  verdict: &Verdict,
) -> LandingRecord {
  let rows = replaced::with_testers_runs(head, testers);
  let landed = main_verdict::with_verdict(with_checks(template, STATE_LANDED, &rows), verdict);
  replaced::with_notes(landed, testers)
}

/// The `ci-timeout` record of a watch or a re-read that ended on its bound, as `bound_end` gives it.
pub(super) fn ci_timeout_end(template: LandingRecord, sha: &str, reason: &str, runs: &[ObservedRun]) -> LandingRecord {
  bound_end(template, sha, STATE_CI_TIMEOUT, reason, runs)
}

/// The record of a watch that ended in `state` on its bound: the commit `sha` is merged to main, and `reason` names the
/// bound that the watch passed and the checks it passed it for. `runs` are the check rows the watch had read.
fn bound_end(template: LandingRecord, sha: &str, state: &str, reason: &str, runs: &[ObservedRun]) -> LandingRecord {
  let error = format!("{sha} is merged to main, but {reason}");
  LandingRecord { error: Some(error), ..with_checks(template, state, runs) }
}

/// Logs each failure that the verdict of `sha` ignores, with its reason.
pub(crate) fn log_ignored(sha: &str, verdict: &Verdict) {
  for ignored in &verdict.ignored {
    tracing::info!(
      target: "charliebot_tasks",
      sha = %sha,
      check = %ignored.check,
      test = ?ignored.test,
      reason = %ignored.reason,
      "land_ci_red_not_counted"
    );
  }
}

/// The red checks of the reference commit's runs, when the head inherits its failures; none otherwise.
async fn inherited_reds<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  reference: &[ObservedRun],
  inherits: bool,
) -> anyhow::Result<Reds> {
  if !inherits {
    return Ok(Reds::default());
  }
  main_verdict::reds(remote, ctx, expectation, reference).await
}

/// Whether the head inherits the failures of its reference commit, the newest settled commit before its group. A
/// reference that is the chain's previous write does not: that write is the red commit this landing's head answers, so
/// a failure the head still has under the same test is new. Any other reference, and a chain with no previous write,
/// leaves the inheritance to the test names.
fn inherits_from(record: &LandingRecord, reference: Option<&str>) -> bool {
  record.prior_write.is_none() || record.prior_write.as_deref() != reference
}

/// Checks, before a commit is written to main, that its required checks can be read at the commit: the required list
/// names checks, and each one is the job of a push or pull_request workflow. The observation after the write reads the
/// same things, so a failure here refuses the write. A repository without the list has no list to read before the
/// write: its reported checks are read after it, as `observe` reads them. A repository without the CI gate has no
/// checks to read.
pub(crate) async fn check_before_write(ctx: &TaskLanding, sha: &str, gated: bool) -> anyhow::Result<()> {
  if !gated || !has_required_checks(&ctx.worktree, sha).await? {
    return Ok(());
  }
  expectation_at(ctx, sha).await.map(|_| ())
}

/// The `landing-error` record of a landing that stopped on the commit of `template`, with its cause named. The record
/// holds no queue entry: the queued command released its own, or names in `error` why it could not.
pub(crate) fn errored(template: LandingRecord, error: &anyhow::Error) -> LandingRecord {
  LandingRecord {
    state: STATE_LANDING_ERROR.to_string(),
    error: Some(format!("{error:#}")),
    queue_ref: None,
    ..template
  }
}

/// The verdict of `observe`, or the `landing-error` record of an observation that failed after the write. The commit is
/// on main either way, and the record names the cause, so it never stays `waiting`.
pub(crate) async fn observe_or_error<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  written: LandingRecord,
  cadence: Cadence,
) -> LandingRecord {
  let sha = written.sha.clone();
  match observe(remote, ctx, written.clone(), cadence).await {
    Ok(record) => record,
    Err(error) => {
      let cause = format!("{error:#}");
      tracing::error!(target: "charliebot_tasks", sha = %sha, cause = %cause, "land_observe_failed");
      errored(written, &error)
    }
  }
}

/// The end of a queued command, once its claim is released. `named` is the sha that the command's record names: the
/// queued head before the command writes main, the written commit after it. An error ends that `waiting` record as
/// `landing-error` with its cause, so no record stays `waiting` once the command ends. A landing that failed before its
/// write keeps its error as the command's end. One that failed after its write, while main holds the commit, ends as
/// its record. A record that a newer call replaced, and an end that is not an error, keep their end.
pub(crate) fn end_queued(ctx: &TaskLanding, named: &str, end: anyhow::Result<QueueEnd>) -> anyhow::Result<QueueEnd> {
  let Err(error) = &end else {
    return end;
  };
  let Some(record) = read_landing_record(&ctx.session_dir)? else {
    return end;
  };
  if record.state != STATE_WAITING || record.sha != named {
    return end;
  }
  let cause = format!("{error:#}");
  tracing::error!(target: "charliebot_tasks", sha = %named, cause = %cause, "land_queued_command_ended_in_error");
  let written = record.pushed_at.is_some();
  let record = errored(record, error);
  if !write_queued_record(&ctx.session_dir, named, &record)? {
    return Ok(QueueEnd::Superseded);
  }
  if written { Ok(QueueEnd::Record(Box::new(record))) } else { end }
}

/// The CI judgment of a record's commit, read now. A pending judgment names the checks it waits for.
pub(super) enum Read {
  /// The verdict of the commit's failures against its parent and the newest main commit, with the check rows of the
  /// commit's runs and the verdict runs of its replaced checks.
  Judged { verdict: Verdict, head: Vec<ObservedRun>, testers: Vec<Tester> },
  /// A run that the verdict needs has not concluded. `detail` names it; `head` holds the runs of the commit, and
  /// `waiting` holds the commit that the read stopped at, with its runs, when that commit is not the head.
  Pending { detail: String, head: Vec<ObservedRun>, waiting: Option<(String, Vec<ObservedRun>)> },
}

/// The verdict of a landed record's failures, read now: the judgment `observe` made, over the runs that the record's
/// commit, its parent and the newest main commit hold now. A run that has not concluded makes the read `Pending`, and a
/// run that cannot be read is an error.
pub(super) async fn read_verdict<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: &LandingRecord,
) -> anyhow::Result<Read> {
  if !has_required_checks(&ctx.worktree, &record.sha).await? {
    return read_reported(remote, ctx, &record.sha).await;
  }
  let base = record.base_before.as_deref().context("the record names no base before its write")?;
  let expectation = expectation_at(ctx, &record.sha).await?;
  let head = expectation.with_not_run(&runs_once(remote, ctx, &record.sha).await?);
  let awaited = expectation.awaited(&head);
  if !awaited.is_empty() {
    let detail = format!("the CI of {} is not complete: {}", record.sha, awaited.join(", "));
    return Ok(Read::Pending { detail, head, waiting: None });
  }
  let testers = match replaced::settle(remote, ctx, &record.sha, &expectation, &head).await? {
    Settle::Settled(testers) => testers,
    Settle::Waiting { pending, waiting_on } => {
      let detail =
        format!("the verdict of the replaced checks of {} is not settled: {}", record.sha, pending.join(", "));
      return Ok(Read::Pending { detail, head, waiting: waiting_on });
    }
  };
  let (reference, reference_runs) = match replaced::reference(remote, ctx, base, &expectation).await? {
    Reference::Settled { commit, runs } => (commit, runs),
    Reference::Running { commit, runs } => {
      let unconcluded = expectation.unconcluded(&runs).join(", ");
      let detail = format!("the CI of {commit} is still running: {unconcluded}");
      return Ok(Read::Pending { detail, head, waiting: Some((commit, runs)) });
    }
  };
  let inherits = inherits_from(record, reference.as_deref());
  let findings = main_verdict::findings(remote, ctx, &expectation, &head).await?;
  let parent_reds = inherited_reds(remote, ctx, &expectation, &reference_runs, inherits).await?;
  let against_parent = main_verdict::classify(&findings, &parent_reds, inherits, None);
  if against_parent.new.is_empty() {
    return Ok(Read::Judged { verdict: against_parent, head, testers });
  }
  let judge = |current: Option<(&str, &Reds)>| main_verdict::classify(&findings, &parent_reds, inherits, current);
  match main_verdict::newest_main(remote, ctx, &expectation, &record.sha, &judge, &mut None, None).await? {
    NewestMain::Judged(verdict) => Ok(Read::Judged { verdict, head, testers }),
    NewestMain::Pending { tip, pending, runs } => Ok(Read::Pending {
      detail: format!("the CI of main's tip {tip} is still running ({})", pending.join(", ")),
      head,
      waiting: Some((tip, runs)),
    }),
  }
}

/// The verdict of a commit in a repository without the list, read once: the newest reported run of each check decides
/// it, a replaced check takes the verdict of a later commit of main (`replaced::settle_checks`), and a check that has
/// not finished, or a commit that GitHub reports no check for, makes the read `Pending`. A pending read keeps every run
/// of the commit in `head`, replaced ones included, since a commit whose runs were all replaced has started.
async fn read_reported<R: LandRemote>(remote: &R, ctx: &TaskLanding, sha: &str) -> anyhow::Result<Read> {
  let observed = runs_once(remote, ctx, sha).await?;
  if observed.is_empty() {
    let detail = format!("GitHub reports no check of {sha} yet");
    return Ok(Read::Pending { detail, head: Vec::new(), waiting: None });
  }
  let all = reported_head::newest_by_name(observed.clone());
  let (head, checks) = reported_head::split(observed, ReplacedRuns::Settle);
  let pending = reported_head::pending_names(&head);
  if !pending.is_empty() {
    let detail = format!("the CI of {sha} is not complete: {}", pending.join(", "));
    return Ok(Read::Pending { detail, head: all, waiting: None });
  }
  match replaced::settle_checks(remote, ctx, sha, &checks).await? {
    Settle::Settled(testers) => {
      let verdict = Verdict { new: reported_head::failures(&head), ..Default::default() };
      Ok(Read::Judged { verdict, head, testers })
    }
    Settle::Waiting { pending, waiting_on } => {
      let detail = format!("the verdict of the replaced checks of {sha} is not settled: {}", pending.join(", "));
      Ok(Read::Pending { detail, head: all, waiting: waiting_on })
    }
  }
}

/// The runs of `sha` for a one-shot read: an error that names the reset when GitHub's rate limit holds them. The read
/// does not wait, since the caller ends its turn.
async fn runs_once<R: LandRemote>(remote: &R, ctx: &TaskLanding, sha: &str) -> anyhow::Result<Vec<ObservedRun>> {
  watch_clock::runs_of(remote.observed_runs(ctx, sha).await?, sha)
}

/// The verdict of a landed record's failures, read now; `read_verdict` for a caller that needs the verdict. A run that
/// has not concluded is an error that names it, so the caller reads the record again when it settles.
pub(crate) async fn record_verdict<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: &LandingRecord,
) -> anyhow::Result<Verdict> {
  match read_verdict(remote, ctx, record).await? {
    Read::Judged { verdict, .. } => Ok(verdict),
    Read::Pending { detail, .. } => {
      anyhow::bail!("{detail}; read the record again when it settles")
    }
  }
}

/// The landing record `template` becomes once `runs` settled: the state, the check rows, the last completed time and
/// no queue entry, since the entry is released by the write. A superseded or replaced run keeps no row: it holds no
/// verdict, so the record would otherwise read a cancelled check as a failure. A replaced check's row is its verdict
/// run, which the caller adds to `runs`.
pub(crate) fn with_checks(template: LandingRecord, state: &str, runs: &[ObservedRun]) -> LandingRecord {
  let held: Vec<&ObservedRun> = runs
    .iter()
    .filter(|run| {
      !ci_gate::superseded(run) && !ci_gate::replaced(run) && run.run_conclusion.as_deref() != Some("skipped")
    })
    .collect();
  LandingRecord {
    state: state.to_string(),
    checks: held.iter().map(|run| run.row()).collect(),
    ci_passed_at: held.iter().filter_map(|run| run.completed_at.clone()).max(),
    queue_ref: None,
    new_failures: None,
    error: None,
    ..template
  }
}

/// The failures of one run's job, read from its `<job>-junit` artifact. `None` when the run has no workflow run to hold
/// an artifact, or the job uploaded no report. A report that is present must parse.
pub(crate) async fn github_failing_tests(
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<Option<JobFailures>> {
  let gh = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  github_failing_tests_with(&gh, workdir, repo, run).await
}

/// The failed steps of one run's job, read from its job page; empty when no step failed.
pub(crate) async fn github_failed_steps(workdir: &Path, repo: &str, run: &ObservedRun) -> anyhow::Result<Vec<String>> {
  let job_url = run.url.as_deref().with_context(|| format!("{} has no job page URL", run.name))?;
  let gh = |args: Vec<String>| async move { run_gh(workdir, &args).await };
  time_limit::failed_steps(&gh, repo, job_url).await
}

/// `github_failing_tests` over any `gh` runner, so a test answers each call that the read makes.
pub(crate) async fn github_failing_tests_with<Run, Fut>(
  gh: &Run,
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<Option<JobFailures>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let Some(run_id) = run.run_id else {
    return Ok(None);
  };
  let artifact = format!("{}{JUNIT_SUFFIX}", run.name);
  let report = format!("the report {artifact} of run {run_id}");
  // The artifacts this run uploaded under that name: the report is the one row, and none means the job uploaded no
  // report.
  let endpoint = format!("repos/{repo}/actions/runs/{run_id}/artifacts?name={artifact}");
  let listed = match read_paged(gh, &EtagCache::default(), &endpoint, Some("artifacts")).await? {
    PagedRead::Items(items) => items,
    PagedRead::RateLimited { reset } => return Err(RateLimited::new(report, reset)?.into()),
  };
  let uploaded = listed.iter().any(|item| string_field(item, "name").as_deref() == Some(artifact.as_str()));
  if !uploaded {
    return Ok(None);
  }
  let scratch = ScratchDir::create()?;
  let download = gh(vec![
    "run".to_string(),
    "download".to_string(),
    run_id.to_string(),
    "--repo".to_string(),
    repo.to_string(),
    "--name".to_string(),
    artifact.clone(),
    "--dir".to_string(),
    scratch.path().display().to_string(),
  ])
  .await?;
  if !download.success {
    // gh's message names GitHub's rate limit when the limit refused the download.
    if download.stderr.contains("rate limit") {
      let reset = rate_limit_reset(gh).await?;
      return Err(RateLimited::new(report, reset)?.into());
    }
    anyhow::bail!("gh run download {run_id} --name {artifact} failed: {}", download.stderr.trim());
  }
  let mut reports = xml_files(scratch.path())?;
  reports.sort();
  let mut tests = Vec::new();
  for report in reports {
    let xml = fs::read_to_string(&report).with_context(|| format!("cannot read {}", report.display()))?;
    match junit::failing_tests(&xml).with_context(|| format!("{} of {artifact}", report.display())) {
      Ok(found) => tests.extend(found),
      Err(error) => return unparseable_report(gh, workdir, repo, run, error).await,
    }
  }
  Ok(Some(JobFailures::Tests(tests)))
}

/// The epoch second at which GitHub's core rate limit lifts. GitHub does not count `/rate_limit` against that limit, so
/// the read answers while the limit holds.
async fn rate_limit_reset<Run, Fut>(gh: &Run) -> anyhow::Result<i64>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  match rest_get(gh, "rate_limit", None).await? {
    RestOutcome::Body { value, .. } => {
      value.pointer("/resources/core/reset").and_then(Value::as_i64).context("gh api rate_limit names no core reset")
    }
    RestOutcome::RateLimited { reset } => Ok(reset),
    RestOutcome::NotModified => anyhow::bail!("gh api rate_limit answered 304 to a GET without an ETag"),
  }
}

/// The failures of a job whose report does not parse: the time limit that cut the report off, when the run data names
/// one. Otherwise the parse error stands; a lookup that fails joins it, so the report's cause is never lost. A lookup
/// that a rate limit refuses is the `RateLimited` error, which the watch waits out before it reads the report again.
async fn unparseable_report<Run, Fut>(
  gh: &Run,
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
  error: anyhow::Error,
) -> anyhow::Result<Option<JobFailures>>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let lookup = match run.url.as_deref() {
    Some(job_url) => time_limit::timed_out_step(gh, workdir, repo, job_url).await,
    None => Err(anyhow::anyhow!("{} has no job page URL", run.name)),
  };
  match lookup {
    Ok(Some(step)) => Ok(Some(JobFailures::CutOff(step.note()))),
    Ok(None) => Err(error),
    Err(lookup) if lookup.is::<RateLimited>() => Err(lookup),
    Err(lookup) => Err(error.context(format!("its step's time limit cannot be read: {lookup:#}"))),
  }
}

/// The `.xml` files that directly hold a downloaded artifact.
fn xml_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
    let path = entry.with_context(|| format!("cannot list {}", dir.display()))?.path();
    if path.extension().is_some_and(|extension| extension == "xml") {
      files.push(path);
    }
  }
  Ok(files)
}

/// A directory under the system temporary directory that is removed when it drops.
struct ScratchDir(PathBuf);

impl ScratchDir {
  fn create() -> anyhow::Result<Self> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let path = std::env::temp_dir().join(format!("charliebot-junit-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
    Ok(Self(path))
  }

  fn path(&self) -> &Path {
    &self.0
  }
}

impl Drop for ScratchDir {
  fn drop(&mut self) {
    if let Err(error) = fs::remove_dir_all(&self.0) {
      tracing::warn!(
        target: "charliebot_tasks",
        path = %self.0.display(),
        error = %error,
        "land_junit_scratch_remove_failed"
      );
    }
  }
}
