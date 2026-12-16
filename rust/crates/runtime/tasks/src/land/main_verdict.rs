//! The verdict of a landed commit's red runs: which of their failures count against the commit.
//!
//! A failure of the head counts only when two things hold. The parent the write replaced did not have it, under the
//! same test and detail (`inherits`). The newest main commit still holds it: main fixed a failure that is no longer
//! there, and a flake that main did not reproduce is not there either. The newest main is the head itself while no
//! later commit has landed, and then every failure the parent lacks counts. A check that runs only on pull requests is
//! never cleared by the newest main: a main commit's run of it tests another diff. Each ignored failure names its
//! reason, so the landing report can name it.

use std::collections::{BTreeMap, BTreeSet};

use super::ci_gate::{Expectation, ObservedRun, TIMEOUT_SECS, is_failure};
use super::junit::{JobFailures, TestId};
use super::record::{LandingRecord, NewFailure, STATE_CI_FAILED, STATE_LANDED};
use super::shared::{LandRemote, TaskLanding, remote_main_tip};
use super::watch_clock::{self, WatchClock};
use crate::land_queue::Cadence;
use crate::review_text;

/// The red checks of one commit's runs, by check name: the failing tests its red runs name. A check whose red run names
/// no test is unknown, and then it holds every failure of the check.
#[derive(Debug, Default)]
pub(crate) struct Reds(BTreeMap<String, Option<BTreeSet<TestId>>>);

impl Reds {
  /// Records one red run of `check` with the tests it names; a red run that names none makes the check unknown.
  pub(super) fn add(&mut self, check: &str, tests: Option<Vec<TestId>>) {
    match tests.filter(|tests| !tests.is_empty()) {
      None => {
        self.0.insert(check.to_string(), None);
      }
      Some(tests) => {
        if let Some(known) = self.0.entry(check.to_string()).or_insert_with(|| Some(BTreeSet::new())) {
          known.extend(tests);
        }
      }
    }
  }

  /// Whether the commit still holds a failure: a red run of `check` names `test`, or names no test at all. An unknown
  /// check holds it, so a failure that cannot be told apart is counted.
  fn holds(&self, check: &str, test: Option<&TestId>) -> bool {
    match (self.0.get(check), test) {
      (None, _) => false,
      (Some(_), None) => true,
      (Some(None), Some(_)) => true,
      (Some(Some(known)), Some(test)) => known.contains(test),
    }
  }

  /// Whether the parent had a failure under the same test and detail, which the head inherits.
  fn had(&self, check: &str, test: &TestId) -> bool {
    matches!(self.0.get(check), Some(Some(known)) if known.contains(test))
  }
}

/// A failure of the head's red runs: the check, the failing test (`None` when the check names none), the job's url, and
/// whether the check runs only on pull requests, so that no run on main can clear the failure. `cut_off` is the note of
/// the time limit that cut the job's report off; such a finding names no test.
pub(crate) struct Finding {
  pub(super) check: String,
  pub(super) test: Option<TestId>,
  pub(super) url: Option<String>,
  pub(super) pull_request_only: bool,
  pub(super) cut_off: Option<String>,
}

/// A failure the head does not count, with the reason it does not. `cut_off` is the note of the time limit that cut the
/// job's report off, when one did.
pub(crate) struct Ignored {
  pub(crate) check: String,
  pub(crate) test: Option<String>,
  pub(crate) reason: String,
  pub(crate) cut_off: Option<String>,
}

/// The judgment of a commit's failures: the ones that count against it, and the ones it ignores.
#[derive(Default)]
pub(crate) struct Verdict {
  pub(crate) new: Vec<NewFailure>,
  pub(crate) ignored: Vec<Ignored>,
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
pub(crate) fn classify(findings: &[Finding], parent: &Reds, inherits: bool, current: Option<(&str, &Reds)>) -> Verdict {
  let mut verdict = Verdict { main: current.map(|(tip, _)| tip.to_string()), ..Verdict::default() };
  for finding in findings {
    let inherited = match &finding.test {
      Some(test) => inherits && parent.had(&finding.check, test),
      None => false,
    };
    let reason = if inherited {
      Some("the parent commit fails the same test with the same detail, so the parent holds it".to_string())
    } else {
      match current {
        Some((tip, reds)) if !finding.pull_request_only && !reds.holds(&finding.check, finding.test.as_ref()) => {
          Some(format!("the newest main {tip} does not fail it: main fixed it, or the run did not reproduce it"))
        }
        _ => None,
      }
    };
    match reason {
      Some(reason) => verdict.ignored.push(Ignored {
        check: finding.check.clone(),
        test: finding.test.as_ref().map(|test| test.name.clone()),
        reason,
        cut_off: finding.cut_off.clone(),
      }),
      None => {
        let failure = NewFailure {
          check: finding.check.clone(),
          test: finding.test.as_ref().map(|test| test.name.clone()),
          url: finding.url.clone(),
          cut_off: finding.cut_off.clone(),
        };
        if !verdict.new.contains(&failure) {
          verdict.new.push(failure);
        }
      }
    }
  }
  verdict
}

/// The findings of the runs of a head: one per failing test, or one per red run that names no test.
pub(crate) async fn findings<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  runs: &[ObservedRun],
) -> anyhow::Result<Vec<Finding>> {
  let mut found = Vec::new();
  for run in expectation.red(runs) {
    let pull_request_only = expectation.runs_only_on_pull_requests(&run.name);
    let failures = remote.failing_tests(ctx, run).await?;
    let cut_off = failures.as_ref().and_then(JobFailures::cut_off).map(str::to_string);
    match failures.and_then(JobFailures::named_tests) {
      Some(tests) if !tests.is_empty() => {
        for test in tests {
          found.push(Finding {
            check: run.name.clone(),
            test: Some(test),
            url: run.url.clone(),
            pull_request_only,
            cut_off: None,
          });
        }
      }
      _ => {
        found.push(Finding { check: run.name.clone(), test: None, url: run.url.clone(), pull_request_only, cut_off })
      }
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
  for run in expectation.red(runs) {
    reds.add(&run.name, remote.failing_tests(ctx, run).await?.and_then(JobFailures::named_tests));
  }
  Ok(reds)
}

/// The newest main commit, read after the head's verdict.
pub(crate) enum NewestMain {
  /// The head is the newest main commit: no later commit has landed.
  Head,
  /// A later commit whose required checks have all concluded, with its red checks.
  Settled { tip: String, reds: Reds },
  /// A later commit whose required checks are still pending at the bound, with the `name (event)` of each pending run.
  Pending { tip: String, pending: Vec<String> },
}

/// Reads the newest main commit. With `watch`, a commit whose checks are pending waits until the watch time limit, and
/// each read of its runs is noted on the watch clock; without it, the newest main is read once. A rate limit on a read
/// is the `RateLimited` error, and queued time past its bound is the `QueueExpired` error.
pub(crate) async fn newest_main<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  head: &str,
  mut watch: Option<(&mut WatchClock, Cadence)>,
) -> anyhow::Result<NewestMain> {
  let published = review_text::review_published_branch(&ctx.base_branch);
  loop {
    let tip = remote_main_tip(&ctx.worktree, published).await?;
    if tip == head {
      return Ok(NewestMain::Head);
    }
    let runs = watch_clock::runs_of(remote.observed_runs(ctx, &tip).await?, &tip)?;
    if let Some((clock, _)) = watch.as_mut() {
      clock.note(|url| async move { remote.run_jobs(ctx, &url).await }, expectation, &tip, &runs).await?;
    }
    let pending = expectation.pending(&runs);
    if pending.is_empty() {
      return Ok(NewestMain::Settled { reds: reds(remote, ctx, expectation, &runs).await?, tip });
    }
    let Some((clock, cadence)) = watch.as_mut() else {
      return Ok(NewestMain::Pending { tip, pending });
    };
    if clock.ci_elapsed() > TIMEOUT_SECS {
      return Ok(NewestMain::Pending { tip, pending });
    }
    tokio::time::sleep(cadence.poll).await;
  }
}
