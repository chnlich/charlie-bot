//! The gate of a pull request head in a repository that holds no `dev/required-checks.txt`: the checks that GitHub
//! reports for the head decide it. The gate waits, within the watch's bound, until every reported check has finished.
//! Each check counts by its newest run; a skipped or neutral run passes, and any other newest result refuses the head
//! and names the check and its run link. A head that GitHub reports no check for within the start bound is not
//! started, and it never counts as green. The head gate never reads main, so a failure on the head refuses it outright.
//! The post-merge watch settles a push run that GitHub replaced before it started from the later commits of main, as
//! the listed watch does (`ReplacedRuns::Settle`). The head gate counts such a run as any other
//! (`ReplacedRuns::Count`), since a head has no later commit of main to take its verdict from. The land queue and the
//! post-merge watch judge a head by these same rules, through `await_reported` and `failures`.

use std::collections::BTreeMap;

use super::ci_gate::{self, NOT_STARTED_SECS, ObservedRun, RunsRead};
use super::main_verdict::Watch;
use super::record::NewFailure;
use super::replaced::{self, Settle, Tester};
use super::shared::{LandRemote, TaskLanding};
use super::watch_clock::{self, RateLimited, WatchClock};

/// How a wait counts a check run that GitHub replaced before it started. Such a run holds no verdict of its commit.
#[derive(Clone, Copy)]
pub(super) enum ReplacedRuns {
  /// The run counts as any other run.
  Count,
  /// The run is dropped, and its check's verdict comes from the later commits of main (`replaced::settle_checks`).
  Settle,
}

/// What the checks that GitHub reports for a head came to. Each variant carries the newest run of each check.
pub(crate) enum ReportedGate {
  /// Every reported check's newest run passed, or was skipped or neutral. `testers` holds the verdict run of each
  /// replaced check; it is empty unless the wait settles replaced runs.
  Clear { runs: Vec<ObservedRun>, testers: Vec<Tester> },
  /// The newest run of a check did not pass. `named` names each such check, its conclusion and its run link.
  Failed { runs: Vec<ObservedRun>, testers: Vec<Tester>, named: String },
  /// A check that did not settle within the bound, or no check reported within the start bound. `named` says which, and
  /// `not_started` is true for the second case.
  Unsettled { runs: Vec<ObservedRun>, not_started: bool, named: String },
}

/// Waits for the checks that GitHub reports for `sha`, then judges their newest runs. The wait counts on the watch
/// clock from `watch.since`. A read that GitHub's rate limit holds is waited out on that clock. Under
/// `ReplacedRuns::Settle` a check whose push run was replaced is judged by its verdict run on a later commit of main,
/// which the wait waits for within the same bound.
pub(super) async fn await_reported<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  sha: &str,
  watch: Watch<'_>,
  replaced_runs: ReplacedRuns,
) -> anyhow::Result<ReportedGate> {
  let mut clock = WatchClock::start(watch.since, watch.cadence.poll)?;
  loop {
    let round = tokio::time::Instant::now();
    let elapsed = clock.ci_elapsed();
    let observed = match remote.observed_runs(ctx, sha).await? {
      RunsRead::Runs(runs) => runs,
      RunsRead::RateLimited { reset } => {
        if clock.wait_out(reset).await {
          continue;
        }
        let limited = RateLimited::new(format!("the checks of {sha}"), reset)?;
        let named = watch_clock::reason(&limited);
        return Ok(ReportedGate::Unsettled { runs: Vec::new(), not_started: false, named });
      }
    };
    if observed.is_empty() {
      if elapsed > NOT_STARTED_SECS {
        let named =
          format!("GitHub reports no check of {sha} {elapsed} s after the head's push: the checks have not started");
        return Ok(ReportedGate::Unsettled { runs: Vec::new(), not_started: true, named });
      }
    } else {
      let (runs, checks) = split(observed, replaced_runs);
      let mut unfinished: Vec<String> = pending_names(&runs).into_iter().map(str::to_string).collect();
      if unfinished.is_empty() {
        match replaced::settle_checks(remote, ctx, sha, &checks).await? {
          Settle::Settled(testers) => return Ok(judge(sha, runs, testers)),
          Settle::Waiting { pending, .. } => unfinished = pending,
        }
      }
      if elapsed > watch.limit_secs {
        let named =
          format!("the checks of {sha} have not finished within {} s: {}", watch.limit_secs, unfinished.join(", "));
        return Ok(ReportedGate::Unsettled { runs, not_started: false, named });
      }
    }
    watch_clock::sleep_to_next_check(watch.cadence.check_poll, round).await;
  }
}

/// The newest runs of `observed` that count toward the verdict of its commit, and the replaced checks that `observed`
/// leaves to a later commit of main. Under `ReplacedRuns::Settle` a replaced run is dropped before the newest runs are
/// taken, so it never counts as pending or failed.
pub(super) fn split(observed: Vec<ObservedRun>, replaced_runs: ReplacedRuns) -> (Vec<ObservedRun>, Vec<String>) {
  match replaced_runs {
    ReplacedRuns::Count => (newest_by_name(observed), Vec::new()),
    ReplacedRuns::Settle => {
      let checks = ci_gate::replaced_checks(&observed);
      let counted: Vec<ObservedRun> = observed.into_iter().filter(|run| !ci_gate::replaced(run)).collect();
      (newest_by_name(counted), checks)
    }
  }
}

/// The newest run of each check name, by check run id. A rerun leaves its older run beside the newer one, and only the
/// newer run is the check's verdict; runs that tie on the newest id all count.
pub(crate) fn newest_by_name(runs: Vec<ObservedRun>) -> Vec<ObservedRun> {
  let mut newest: BTreeMap<String, i64> = BTreeMap::new();
  for run in &runs {
    newest.entry(run.name.clone()).and_modify(|id| *id = (*id).max(run.id)).or_insert(run.id);
  }
  runs.into_iter().filter(|run| newest.get(&run.name) == Some(&run.id)).collect()
}

/// The names of the checks whose newest run has not finished. A check run with no conclusion is queued or running. A
/// check run whose workflow run is still going may have a job that GitHub has not reported yet, so the workflow run's
/// conclusion decides too.
pub(crate) fn pending_names(runs: &[ObservedRun]) -> Vec<&str> {
  runs
    .iter()
    .filter(|run| run.conclusion.is_none() || (run.event.is_some() && run.run_conclusion.is_none()))
    .map(|run| run.name.as_str())
    .collect()
}

/// The newest runs that did not pass: each run whose conclusion is not green.
fn failing(runs: &[ObservedRun]) -> Vec<&ObservedRun> {
  runs.iter().filter(|run| !run.conclusion.as_deref().is_some_and(ci_gate::is_green)).collect()
}

/// The failures of the settled newest runs of a head, one per run that did not pass: the check, and its run link.
pub(crate) fn failures(runs: &[ObservedRun]) -> Vec<NewFailure> {
  failing(runs)
    .into_iter()
    .map(|run| NewFailure { check: run.name.clone(), test: None, step: None, url: run.url.clone(), cut_off: None })
    .collect()
}

/// Judges the newest runs of a head whose checks have all finished: each must have passed, and any that did not
/// refuses the head with its check, conclusion and run link. `testers` do not decide the head: a failure in a verdict
/// run counts against the later commit that holds it.
fn judge(sha: &str, runs: Vec<ObservedRun>, testers: Vec<Tester>) -> ReportedGate {
  let failed: Vec<String> = failing(&runs)
    .into_iter()
    .map(|run| {
      format!(
        "{} ended {} at {}",
        run.name,
        run.conclusion.as_deref().unwrap_or_default(),
        run.url.as_deref().unwrap_or("no run link")
      )
    })
    .collect();
  if failed.is_empty() {
    return ReportedGate::Clear { runs, testers };
  }
  let named = format!(
    "the checks of {sha} did not pass: {}. Repair each failure, or rerun the failed check if it looks unrelated, then \
     merge again",
    failed.join("; ")
  );
  ReportedGate::Failed { runs, testers, named }
}
