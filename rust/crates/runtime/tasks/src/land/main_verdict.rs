//! The verdict of a commit's red runs: which of their failures count against the commit.
//!
//! A failure is keyed by the test that failed, or by the failed step of a job that names no test. A failure of the head
//! counts only when two things hold. The reference commit of the head (`replaced::reference`) did not have it, under the
//! same key (`inherits`). The
//! newest main commit still holds it: main fixed a failure that is no longer there, and a flake that main did not
//! reproduce is not there either. The newest main commit is the first main commit after the head whose runs have
//! concluded (`newest_main`). When that commit still holds a failure, or none has concluded, the tip of main is read
//! first and waited for, and the wait keeps that tip. The newest main is the head itself while no later commit has
//! landed, and then every failure the reference lacks counts. A check that runs only on pull requests is never cleared by
//! the newest main: a main commit's run of it tests another diff. Each ignored failure names its reason, so the landing
//! report can name it.
//! A failure the head adds that the newest main commit no longer holds is also kept as `repaired`, so a landed record
//! still lists it.
//!
//! Before a head enters the queue, the same keys compare it with the newest main commit whose runs have concluded
//! (`concluded_main`): a failure that commit also has does not stop the change.

use std::collections::{BTreeMap, BTreeSet};

use tokio::time::Instant;

use super::ci_gate::{Expectation, ObservedRun, TIMEOUT_SECS, is_failure, is_green};
use super::expectation::{expectation_at, has_required_checks};
use super::history;
use super::junit::{JobFailures, TestId};
use super::record::{LandingRecord, NewFailure, STATE_CI_FAILED, STATE_LANDED};
use super::shared::{LandRemote, TaskLanding, fetch_base, remote_main_tip};
use super::watch_clock::{self, WatchClock};
use crate::land_queue::Cadence;
use crate::review_text;

/// One failure of a red run: the test that failed, or the failed step of a job that names no test.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Failed {
  Test(TestId),
  Step(String),
}

/// The red checks of one commit's runs, by check name: the failures its red runs have. A check whose red run names no
/// failure is unknown, and then it holds every failure of the check.
#[derive(Debug, Default)]
pub(crate) struct Reds(BTreeMap<String, Option<BTreeSet<Failed>>>);

impl Reds {
  /// Records one red run of `check` with its failures; a red run that has none makes the check unknown.
  pub(super) fn add(&mut self, check: &str, failed: Vec<Failed>) {
    if failed.is_empty() {
      self.0.insert(check.to_string(), None);
      return;
    }
    if let Some(known) = self.0.entry(check.to_string()).or_insert_with(|| Some(BTreeSet::new())) {
      known.extend(failed);
    }
  }

  /// Whether the commit still holds a failure: a red run of `check` has `failed`, or the check is unknown. An unknown
  /// check holds it, so a failure that cannot be told apart is counted.
  fn holds(&self, check: &str, failed: Option<&Failed>) -> bool {
    match (self.0.get(check), failed) {
      (None, _) => false,
      (Some(_), None) => true,
      (Some(None), Some(_)) => true,
      (Some(Some(known)), Some(failed)) => known.contains(failed),
    }
  }

  /// Whether the parent had `failed` of `check`, which the head inherits.
  fn had(&self, check: &str, failed: &Failed) -> bool {
    matches!(self.0.get(check), Some(Some(known)) if known.contains(failed))
  }
}

/// A failure of the head's red runs: the check, the failure (`None` when the check names none), the job's url, and
/// whether the check runs only on pull requests, so that no run on main can clear the failure. `cut_off` is the note of
/// the time limit that cut the job's report off; such a finding is keyed by the step that the limit stopped.
pub(crate) struct Finding {
  pub(super) check: String,
  pub(super) failed: Option<Failed>,
  pub(super) url: Option<String>,
  pub(super) pull_request_only: bool,
  pub(super) cut_off: Option<String>,
}

/// A failure the head does not count, with the reason it does not. `cut_off` is the note of the time limit that cut the
/// job's report off, when one did.
pub(crate) struct Ignored {
  pub(crate) check: String,
  pub(crate) test: Option<String>,
  pub(crate) step: Option<String>,
  pub(crate) reason: String,
  pub(crate) cut_off: Option<String>,
}

/// The judgment of a commit's failures: the ones that count against it, and the ones it ignores.
#[derive(Default)]
pub(crate) struct Verdict {
  pub(crate) new: Vec<NewFailure>,
  pub(crate) ignored: Vec<Ignored>,
  /// The failures the head adds that the newest main commit no longer holds: they do not count, and a landed record
  /// still lists them.
  pub(crate) repaired: Vec<NewFailure>,
  /// The newest main commit the failures were judged against; `None` when the head is that commit.
  pub(crate) main: Option<String>,
}

/// Whether a record's CI verdict is read again against the newest main: a `ci-failed` record, or a `landed` one whose
/// checks hold a failed row (an inherited red, or one main has since fixed, is then named in the report). A check that
/// did not run is no failure.
pub(crate) fn needs_reread(record: &LandingRecord) -> bool {
  match record.state.as_str() {
    STATE_CI_FAILED => true,
    STATE_LANDED => record.checks.iter().any(|row| row.conclusion.as_deref().is_some_and(is_failure)),
    _ => false,
  }
}

/// The verdict of the head's findings against its parent's reds and, when there is one, the newest main's reds.
pub(super) fn classify(findings: &[Finding], parent: &Reds, inherits: bool, current: Option<(&str, &Reds)>) -> Verdict {
  let mut verdict = Verdict { main: current.map(|(tip, _)| tip.to_string()), ..Verdict::default() };
  for finding in findings {
    let inherited = inherits && finding.failed.as_ref().is_some_and(|failed| parent.had(&finding.check, failed));
    let reason = if inherited {
      Some("the parent commit fails the same failure, so the parent holds it".to_string())
    } else {
      match current {
        Some((tip, reds)) if !finding.pull_request_only && !reds.holds(&finding.check, finding.failed.as_ref()) => {
          Some(format!("the newest main {tip} does not fail it: main fixed it, or the run did not reproduce it"))
        }
        _ => None,
      }
    };
    let failure = NewFailure {
      check: finding.check.clone(),
      test: test_name(finding.failed.as_ref()),
      step: step_name(finding.failed.as_ref()),
      url: finding.url.clone(),
      cut_off: finding.cut_off.clone(),
    };
    match reason {
      Some(reason) => {
        verdict.ignored.push(Ignored {
          check: finding.check.clone(),
          test: failure.test.clone(),
          step: failure.step.clone(),
          reason,
          cut_off: finding.cut_off.clone(),
        });
        // Not inherited, so the newest main cleared it: the head adds the failure, and main repaired it.
        if !inherited {
          push_unique(&mut verdict.repaired, failure);
        }
      }
      None => push_unique(&mut verdict.new, failure),
    }
  }
  verdict
}

fn push_unique(failures: &mut Vec<NewFailure>, failure: NewFailure) {
  if !failures.contains(&failure) {
    failures.push(failure);
  }
}

/// Names a failure by its check and by its test, its failed step, or the note of the time limit that cut its report
/// off. A job whose report names no test and no step is named as unreadable by test.
pub(crate) fn failure_label(check: &str, test: Option<&str>, step: Option<&str>, cut_off: Option<&str>) -> String {
  match (test, step, cut_off) {
    (Some(test), _, _) => format!("{check} {test}"),
    (None, Some(step), Some(note)) => format!("{check} (step: {step}; {note})"),
    (None, Some(step), None) => format!("{check} (step: {step})"),
    (None, None, Some(note)) => format!("{check} ({note})"),
    (None, None, None) => format!("{check} (cannot be read by test: no failing test named)"),
  }
}

/// The failures, each named by `failure_label`.
pub(crate) fn failure_names(failures: &[NewFailure]) -> String {
  failures
    .iter()
    .map(|failure| {
      failure_label(&failure.check, failure.test.as_deref(), failure.step.as_deref(), failure.cut_off.as_deref())
    })
    .collect::<Vec<_>>()
    .join(", ")
}

/// Sets the record's state and verdict fields from `verdict`, whose record's checks have settled. A `ci-failed` record
/// names the failures that count in `new_failures`. A `landed` record names the failures that the newest main repaired
/// in `new_failures`, and names that main commit in `error`, so the report still says which commit has them.
pub(crate) fn with_verdict(record: LandingRecord, verdict: &Verdict) -> LandingRecord {
  if !verdict.new.is_empty() {
    return LandingRecord {
      state: STATE_CI_FAILED.to_string(),
      new_failures: Some(verdict.new.clone()),
      error: None,
      ..record
    };
  }
  let error = match &verdict.main {
    Some(tip) if !verdict.repaired.is_empty() => Some(format!(
      "the newest main {tip} no longer fails them, so they do not count: {}",
      failure_names(&verdict.repaired)
    )),
    _ => None,
  };
  LandingRecord {
    state: STATE_LANDED.to_string(),
    new_failures: (!verdict.repaired.is_empty()).then(|| verdict.repaired.clone()),
    error,
    ..record
  }
}

/// The test a failure names; `None` for a failed step, or for a failure that is unknown.
fn test_name(failed: Option<&Failed>) -> Option<String> {
  match failed {
    Some(Failed::Test(test)) => Some(test.name.clone()),
    Some(Failed::Step(_)) | None => None,
  }
}

/// The failed job step when the run names no failing test.
fn step_name(failed: Option<&Failed>) -> Option<String> {
  match failed {
    Some(Failed::Step(step)) => Some(step.clone()),
    Some(Failed::Test(_)) | None => None,
  }
}

/// Whether the head passes a failure that main's red runs name. That holds for a check that main fails when the head's
/// pull_request run of it concluded green, and for one whose head failures are all known and leave out a failure that
/// main names. A check that main fails without naming its failures is passed only by a green head run.
pub(crate) fn repairs(main: &Reds, head: &[ObservedRun], findings: &[Finding]) -> bool {
  main.0.iter().any(|(check, main_failed)| {
    let head_runs = head.iter().filter(|run| &run.name == check && run.event.as_deref() == Some("pull_request"));
    if head_runs.clone().any(|run| run.conclusion.as_deref().is_some_and(is_green)) {
      return true;
    }
    let Some(main_failed) = main_failed else {
      return false;
    };
    let head_findings: Vec<&Finding> = findings.iter().filter(|finding| &finding.check == check).collect();
    let known = !head_findings.is_empty() && head_findings.iter().all(|finding| finding.failed.is_some());
    known
      && main_failed.iter().any(|failed| !head_findings.iter().any(|finding| finding.failed.as_ref() == Some(failed)))
  })
}

/// The findings of the runs of a head: one per failure of each red run, or one per red run that has none known.
pub(crate) async fn findings<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  runs: &[ObservedRun],
) -> anyhow::Result<Vec<Finding>> {
  let mut found = Vec::new();
  for run in expectation.red(runs) {
    let pull_request_only = expectation.runs_only_on_pull_requests(&run.name);
    let failures = run_failures(remote, ctx, run).await?;
    if failures.failed.is_empty() {
      found.push(Finding {
        check: run.name.clone(),
        failed: None,
        url: run.url.clone(),
        pull_request_only,
        cut_off: failures.cut_off,
      });
      continue;
    }
    for failed in failures.failed {
      found.push(Finding {
        check: run.name.clone(),
        failed: Some(failed),
        url: run.url.clone(),
        pull_request_only,
        cut_off: failures.cut_off.clone(),
      });
    }
  }
  Ok(found)
}

/// The red checks of the runs of one commit.
pub(crate) async fn reds<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  runs: &[ObservedRun],
) -> anyhow::Result<Reds> {
  let mut reds = Reds::default();
  for run in expectation.red_on_main(runs) {
    reds.add(&run.name, run_failures(remote, ctx, run).await?.failed);
  }
  Ok(reds)
}

/// The failures of one red run: its failing tests, or else the failed steps of its job, so a job that names no test is
/// compared by job and step. `cut_off` is the note of the time limit that cut its report off.
struct RunFailures {
  failed: Vec<Failed>,
  cut_off: Option<String>,
}

async fn run_failures<R: LandRemote>(remote: &R, ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<RunFailures> {
  let failures = remote.failing_tests(ctx, run).await?;
  let cut_off = failures.as_ref().and_then(JobFailures::cut_off).map(str::to_string);
  let tests = failures.and_then(JobFailures::named_tests).unwrap_or_default();
  if !tests.is_empty() {
    return Ok(RunFailures { failed: tests.into_iter().map(Failed::Test).collect(), cut_off: None });
  }
  let steps = remote.failed_steps(ctx, run).await?;
  Ok(RunFailures { failed: steps.into_iter().map(Failed::Step).collect(), cut_off })
}

/// The judgment of a head against the newest main commit's reds, or against no main commit when the head is the newest.
/// `Sync` keeps the wait's future `Send`, so a watch can run on a spawned task.
pub(crate) type Judge<'a> = dyn Fn(Option<(&str, &Reds)>) -> Verdict + Sync + 'a;

/// The outcome of `newest_main`: the verdict, or the pinned tip of a wait that is still pending at the time limit.
pub(crate) enum NewestMain {
  Judged(Verdict),
  /// The pinned tip, with the `name (push)` of each of its required runs that has not concluded, and the tip's runs.
  Pending {
    tip: String,
    pending: Vec<String>,
    runs: Vec<ObservedRun>,
  },
}

/// How many first-parent commits of main, from its tip back, the gate reads for the newest commit whose runs concluded.
pub(crate) const MAIN_WALK: usize = 10;

/// The newest main commit whose runs have all concluded, with its red checks, or the pending runs of the tip when none
/// of the walk has concluded.
pub(crate) enum ConcludedMain {
  Found { commit: String, reds: Reds },
  NoneConcluded { pending: Vec<String> },
}

/// Walks the first `MAIN_WALK` first-parent commits from `tip` for the newest one whose runs have all concluded. A commit
/// is judged by the checks its own required list names, and its reds are read for the checks of `head`, the expectation
/// of the head being judged. The walk never waits: a commit with pending runs is passed over, a rate limit on a commit's
/// read is the `RateLimited` error, and the walk ends at a commit that holds no required list. With `clock`, the queue
/// spans of each commit's expected runs are noted on it, so the clock pauses while a required check waits for a runner.
pub(crate) async fn concluded_main<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  tip: &str,
  head: &Expectation,
  clock: Option<&mut WatchClock>,
) -> anyhow::Result<ConcludedMain> {
  let commits = history::first_parent_commits(&ctx.worktree, tip, MAIN_WALK).await?;
  concluded_walk(remote, ctx, &commits, head, clock, |own, runs| own.pending_on_main(runs).is_empty()).await
}

/// Walks `commits`, newest first, for the first commit whose runs `complete` accepts. A commit is judged by the checks
/// its own required list names, and its reds are read for the checks of `head`, the expectation of the head being
/// judged. The walk never waits: a commit that is not complete is passed over, a rate limit on a read is the
/// `RateLimited` error, and the walk ends at a commit that holds no required list. `NoneConcluded` names the pending
/// runs of the first commit that was passed over.
async fn concluded_walk<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  commits: &[String],
  head: &Expectation,
  mut clock: Option<&mut WatchClock>,
  complete: impl Fn(&Expectation, &[ObservedRun]) -> bool,
) -> anyhow::Result<ConcludedMain> {
  let mut passed: Option<Vec<String>> = None;
  for commit in commits {
    if !has_required_checks(&ctx.worktree, commit).await? {
      break;
    }
    let own = expectation_at(ctx, commit).await?;
    let runs = watch_clock::runs_of(remote.observed_runs(ctx, commit).await?, commit)?;
    if let Some(clock) = clock.as_deref_mut() {
      clock.note(|url| async move { remote.run_jobs(ctx, &url).await }, &own, commit, &runs).await?;
    }
    if complete(&own, &runs) {
      return Ok(ConcludedMain::Found { reds: reds(remote, ctx, head, &runs).await?, commit: commit.clone() });
    }
    passed.get_or_insert(own.pending_on_main(&runs));
  }
  Ok(ConcludedMain::NoneConcluded { pending: passed.unwrap_or_default() })
}

/// Whether a commit's runs settle a verdict: its required push checks have all concluded, and none was cancelled. A
/// cancelled run tests no diff, so a commit that holds one clears nothing.
fn verdict_complete(own: &Expectation, runs: &[ObservedRun]) -> bool {
  own.pending_on_main(runs).is_empty()
    && !own.red_on_main(runs).iter().any(|run| run.conclusion.as_deref() == Some("cancelled"))
}

/// The bound of a head's wait: the RFC 3339 time that the CI clock counts from, the cadence (its `check_poll` spaces the
/// reads), and the bound in seconds of CI time after which the wait ends.
#[derive(Clone, Copy)]
pub(crate) struct Watch<'a> {
  pub(crate) since: &'a str,
  pub(crate) cadence: Cadence,
  pub(crate) limit_secs: i64,
}

/// Judges the head against the newest main commit that the wait reads. The first read is the tip of main. When the tip
/// is the head, no later commit has landed and the head is judged alone. Otherwise the newest main commit after the
/// head whose runs are complete is judged first (`clearing_verdict`): when it clears every failure that `judge` counts,
/// the verdict settles on it at once. When it does not, or no commit after the head is complete, the tip is pinned in
/// `pinned` and kept for the rest of the wait. The pinned tip's runs are read until they settle: with `watch`, each
/// read is noted on the watch clock and a pending tip waits until the watch time limit; without it, they are read
/// once. A tip whose check GitHub replaced before it started holds no verdict, so the wait moves to the later tip of
/// main that replaced it. A rate limit on a read is the `RateLimited` error, and queued time past its bound is the
/// `QueueExpired` error.
///
/// Bound of the GitHub reads, per first read: one `ls-remote` of main; when the walk runs, one `git fetch` of main and
/// one `rev-list` of at most `MAIN_WALK` commits after the head, and at most `MAIN_WALK` `observed_runs` reads of them
/// (conditional reads). A pinned tip costs one `observed_runs` read per poll; the tip, when it is walked, is read once
/// more. The walk does not look past the head.
pub(crate) async fn newest_main<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  head: &str,
  judge: &Judge<'_>,
  pinned: &mut Option<String>,
  mut watch: Option<(&mut WatchClock, Cadence)>,
) -> anyhow::Result<NewestMain> {
  let mut tip = match pinned.clone() {
    Some(tip) => tip,
    None => {
      let published = review_text::review_published_branch(&ctx.base_branch);
      let tip = remote_main_tip(&ctx.worktree, published).await?;
      if tip == head {
        return Ok(NewestMain::Judged(judge(None)));
      }
      let clock = watch.as_mut().map(|(clock, _)| &mut **clock);
      if let Some(verdict) = clearing_verdict(remote, ctx, expectation, head, &tip, judge, clock).await? {
        return Ok(NewestMain::Judged(verdict));
      }
      *pinned = Some(tip.clone());
      tip
    }
  };
  loop {
    let round = Instant::now();
    let runs = watch_clock::runs_of(remote.observed_runs(ctx, &tip).await?, &tip)?;
    if let Some((clock, _)) = watch.as_mut() {
      clock.note(|url| async move { remote.run_jobs(ctx, &url).await }, expectation, &tip, &runs).await?;
    }
    let pending = expectation.pending_on_main(&runs);
    if pending.is_empty() {
      let reds = reds(remote, ctx, expectation, &runs).await?;
      return Ok(NewestMain::Judged(judge(Some((&tip, &reds)))));
    }
    let Some((clock, cadence)) = watch.as_mut() else {
      return Ok(NewestMain::Pending { tip, pending, runs });
    };
    if clock.ci_elapsed() > TIMEOUT_SECS {
      return Ok(NewestMain::Pending { tip, pending, runs });
    }
    watch_clock::sleep_to_next_check(cadence.check_poll, round).await;
    if !expectation.replaced_on_main(&runs).is_empty() {
      // GitHub replaced the tip's run before it started, so the tip holds no verdict. The commit that replaced it is a
      // later tip of main, which carries the tip's changes: the wait moves to it once this round's check wait has passed.
      let newer = remote_main_tip(&ctx.worktree, review_text::review_published_branch(&ctx.base_branch)).await?;
      if newer != tip {
        *pinned = Some(newer.clone());
        tip = newer;
        continue;
      }
    }
  }
}

/// The verdict of the newest main commit after `head` whose runs are complete, read from `head..tip`, when that commit
/// clears every failure that `judge` counts. `None` when no commit after the head is complete, or when the newest
/// complete one still holds a failure: the tip is then waited for. With `clock`, the walk notes the queue spans of each
/// commit it reads, so the clock counts the queue time of the commit that it settles on.
async fn clearing_verdict<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  head: &str,
  tip: &str,
  judge: &Judge<'_>,
  clock: Option<&mut WatchClock>,
) -> anyhow::Result<Option<Verdict>> {
  let published = review_text::review_published_branch(&ctx.base_branch);
  fetch_base(&ctx.worktree, published).await?;
  let commits = history::first_parent_commits(&ctx.worktree, &format!("{head}..{tip}"), MAIN_WALK).await?;
  let ConcludedMain::Found { commit, reds } =
    concluded_walk(remote, ctx, &commits, expectation, clock, verdict_complete).await?
  else {
    return Ok(None);
  };
  let verdict = judge(Some((&commit, &reds)));
  Ok(verdict.new.is_empty().then_some(verdict))
}
