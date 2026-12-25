//! The verdict of a commit's red runs: which of their failures count against the commit.
//!
//! A red job's failures are the tests its reports name, keyed by test, and its failed steps, keyed by step. A failure of
//! the head counts only when the reds it is judged against did not have it under the same key (`classify`): the head gate
//! compares the head with the newest concluded main commit, then with the head's base commit, and a failure either
//! holds is inherited rather than new. Each inherited failure names its reason, so the landing can print it
//! (`report_ignored`).
//!
//! `concluded_main` walks main's first-parent commits for the newest one whose runs have concluded: the head gate
//! judges a failing head against it, and holds the head while none of the walk has concluded (`concluded_wait`).

use std::collections::{BTreeMap, BTreeSet};

use super::ci_gate::{Expectation, ObservedRun, is_green};
use super::expectation::{expectation_at, has_required_checks};
use super::failure_key::{JobFailures, TestId, error_lines};
use super::history;
use super::notice;
use super::record::NewFailure;
use super::shared::{LandRemote, TaskLanding};
use super::watch_clock::{self, Noted, WatchClock};
use crate::land_queue::Cadence;

/// One failure of a red run: a test that failed, or a step of its job that failed. A step of a job that names no test
/// carries the failure keys of the job's log (`failure_key::error_lines`), which are empty when the log gave none.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Failed {
  Test(TestId),
  Step(String, BTreeSet<String>),
}

impl Failed {
  /// Whether the two name one test, or one step whatever its error lines say.
  fn same_name(&self, other: &Self) -> bool {
    match (self, other) {
      (Self::Step(step, _), Self::Step(other, _)) => step == other,
      _ => self == other,
    }
  }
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

  /// Whether the parent had `failed` of `check`, which the head inherits. A failed test is the same failure in whichever
  /// check names it: a slow test fails `rust-test` when the change touches it and `rust-test-recheck` when it does not. A
  /// failed step belongs to its check, and is inherited when the parent's same step had each of its error lines; where
  /// either side has no error lines, the step's name decides.
  fn had(&self, check: &str, failed: &Failed) -> bool {
    match failed {
      Failed::Test(_) => self.0.values().flatten().any(|known| known.contains(failed)),
      Failed::Step(_, errors) => {
        let same: Vec<&BTreeSet<String>> = self
          .0
          .get(check)
          .into_iter()
          .flatten()
          .flatten()
          .filter_map(|known| match known {
            Failed::Step(_, known_errors) if known.same_name(failed) => Some(known_errors),
            _ => None,
          })
          .collect();
        !same.is_empty()
          && (errors.is_empty()
            || same.iter().any(|known| known.is_empty())
            || errors.iter().all(|line| same.iter().any(|known| known.contains(line))))
      }
    }
  }
}

/// A failure of the head's red runs: the check, the failure (`None` when the check names none), the job's url, and
/// `cut_off`, the note of the time limit that cut the job's report off; such a job names no test, so its findings are
/// keyed by the steps that failed.
pub(crate) struct Finding {
  pub(super) check: String,
  pub(super) failed: Option<Failed>,
  pub(super) url: Option<String>,
  pub(super) cut_off: Option<String>,
}

/// A failure the head does not count, with the reason it does not.
#[derive(PartialEq, Eq)]
pub(crate) struct Ignored {
  pub(crate) check: String,
  pub(crate) test: Option<String>,
  pub(crate) step: Option<String>,
  pub(crate) reason: String,
}

/// The judgment of a commit's failures: the ones that count against it, and the ones it inherits.
#[derive(Default)]
pub(crate) struct Verdict {
  pub(crate) new: Vec<NewFailure>,
  pub(crate) ignored: Vec<Ignored>,
}

/// The verdict of the head's findings against its parent's reds: a failure the parent had under the same key is
/// inherited and ignored with its reason; every other failure is new.
pub(super) fn classify(findings: &[Finding], parent: &Reds) -> Verdict {
  let mut verdict = Verdict::default();
  for finding in findings {
    let inherited =
      finding.failed.as_ref().is_some_and(|failed| parent.had(&finding.check, failed));
    let failure = NewFailure {
      check: finding.check.clone(),
      test: test_name(finding.failed.as_ref()),
      step: step_name(finding.failed.as_ref()),
      url: finding.url.clone(),
      cut_off: finding.cut_off.clone(),
    };
    if inherited {
      verdict.ignored.push(Ignored {
        check: finding.check.clone(),
        test: failure.test.clone(),
        step: failure.step.clone(),
        reason: "the parent commit fails the same failure, so the parent holds it".to_string(),
      });
    } else {
      push_unique(&mut verdict.new, failure);
    }
  }
  verdict
}

fn push_unique(failures: &mut Vec<NewFailure>, failure: NewFailure) {
  if !failures.contains(&failure) {
    failures.push(failure);
  }
}

/// Prints each failure that the verdict of `sha` ignores, with its reason.
pub(crate) fn report_ignored(sha: &str, verdict: &Verdict) {
  for ignored in &verdict.ignored {
    let detail = match (&ignored.test, &ignored.step) {
      (Some(test), _) => format!(" ({test})"),
      (None, Some(step)) => format!(" (step: {step})"),
      (None, None) => String::new(),
    };
    notice::say(&format!(
      "ignored failure of {sha}: {}{detail}: {}",
      ignored.check, ignored.reason
    ));
  }
}

/// The test a failure names; `None` for a failed step, or for a failure that is unknown.
fn test_name(failed: Option<&Failed>) -> Option<String> {
  match failed {
    Some(Failed::Test(test)) => Some(test.name.clone()),
    Some(Failed::Step(..)) | None => None,
  }
}

/// The failed job step; `None` for a failed test, or for a failure that is unknown.
fn step_name(failed: Option<&Failed>) -> Option<String> {
  match failed {
    Some(Failed::Step(step, _)) => Some(step.clone()),
    Some(Failed::Test(_)) | None => None,
  }
}

/// Whether the head passes a failure that main's red runs name. That holds for a check that main fails when the head's
/// pull_request run of it concluded green, and for one whose head failures are all known and leave out a failure that
/// main names. A check that main fails without naming its failures is passed only by a green head run.
pub(crate) fn repairs(main: &Reds, head: &[ObservedRun], findings: &[Finding]) -> bool {
  main.0.iter().any(|(check, main_failed)| {
    let head_runs =
      head.iter().filter(|run| &run.name == check && run.event.as_deref() == Some("pull_request"));
    if head_runs.clone().any(|run| run.conclusion.as_deref().is_some_and(is_green)) {
      return true;
    }
    let Some(main_failed) = main_failed else {
      return false;
    };
    let head_findings: Vec<&Finding> =
      findings.iter().filter(|finding| &finding.check == check).collect();
    let known =
      !head_findings.is_empty() && head_findings.iter().all(|finding| finding.failed.is_some());
    known
      && main_failed.iter().any(|failed| {
        !head_findings
          .iter()
          .any(|finding| finding.failed.as_ref().is_some_and(|own| own.same_name(failed)))
      })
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
    let failures = run_failures(remote, ctx, run).await?;
    if failures.failed.is_empty() {
      found.push(Finding {
        check: run.name.clone(),
        failed: None,
        url: run.url.clone(),
        cut_off: failures.cut_off,
      });
      continue;
    }
    for failed in failures.failed {
      found.push(Finding {
        check: run.name.clone(),
        failed: Some(failed),
        url: run.url.clone(),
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

/// The failures of one red run: its failing tests first, then the failed steps of its job, so a report of the failures
/// names a test before the step it explains. `cut_off` is the note of the time limit that cut its report off.
struct RunFailures {
  failed: Vec<Failed>,
  cut_off: Option<String>,
}

async fn run_failures<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  run: &ObservedRun,
) -> anyhow::Result<RunFailures> {
  let failures = remote.failing_tests(ctx, run).await?;
  let cut_off = failures.as_ref().and_then(JobFailures::cut_off).map(str::to_string);
  let tests = failures.and_then(JobFailures::named_tests).unwrap_or_default();
  let steps = remote.failed_steps(ctx, run).await?;
  // A step of a job that names no test is told apart by the error lines of its log.
  let errors = if tests.is_empty() && !steps.is_empty() {
    match remote.job_log(ctx, run).await {
      Ok(log) => error_lines(&log),
      Err(error) => {
        eprintln!("the log of {} was not read, so its steps compare by name: {error:#}", run.name);
        BTreeSet::new()
      }
    }
  } else {
    BTreeSet::new()
  };
  let failed = tests
    .into_iter()
    .map(Failed::Test)
    .chain(steps.into_iter().map(|step| Failed::Step(step, errors.clone())))
    .collect();
  Ok(RunFailures { failed, cut_off })
}

/// How many first-parent commits of main, from its tip back, the gate reads for the newest commit whose runs concluded.
pub(crate) const MAIN_WALK: usize = 10;

/// The newest main commit whose runs have all concluded, with its red checks, or the pending runs of the tip when none
/// of the walk has concluded.
pub(crate) enum ConcludedMain {
  Found {
    commit: String,
    reds: Reds,
  },
  /// `noted` is `None` when the walk has no clock, or read no commit's runs.
  NoneConcluded {
    pending: Vec<String>,
    noted: Option<Noted>,
  },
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
  concluded_walk(remote, ctx, &commits, head, clock, |own, runs| {
    own.pending_on_main(runs).is_empty()
  })
  .await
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
  let mut noted = None;
  for commit in commits {
    if !has_required_checks(&ctx.worktree, commit).await? {
      break;
    }
    let own = expectation_at(ctx, commit).await?;
    let runs = watch_clock::runs_of(remote.observed_runs(ctx, commit).await?, commit)?;
    if let Some(clock) = clock.as_deref_mut() {
      noted = Some(
        clock
          .note(|url| async move { remote.run_jobs(ctx, &url).await }, &own, commit, &runs)
          .await?,
      );
    }
    if complete(&own, &runs) {
      return Ok(ConcludedMain::Found {
        reds: reds(remote, ctx, head, &runs).await?,
        commit: commit.clone(),
      });
    }
    passed.get_or_insert(own.pending_on_main(&runs));
  }
  Ok(ConcludedMain::NoneConcluded { pending: passed.unwrap_or_default(), noted })
}

/// The bound of a head's wait: the RFC 3339 time that the CI clock counts from, the cadence (its `check_poll` spaces the
/// reads), and the bound in seconds of CI time after which the wait ends.
#[derive(Clone, Copy)]
pub(crate) struct Watch<'a> {
  pub(crate) since: &'a str,
  pub(crate) cadence: Cadence,
  pub(crate) limit_secs: i64,
}
