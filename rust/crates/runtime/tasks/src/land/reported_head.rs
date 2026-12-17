//! The gate of a pull request head in a repository that holds no `dev/required-checks.txt`: the checks that GitHub
//! reports for the head decide it. The gate waits, within the watch's bound, until every reported check has finished.
//! Each check counts by its newest run; a skipped or neutral run passes, and any other newest result refuses the head
//! and names the check and its run link. A head that GitHub reports no check for within the start bound is not
//! started, and it never counts as green. The gate never reads main, so a failure on the head refuses it outright.

use std::collections::BTreeMap;

use super::ci_gate::{self, NOT_STARTED_SECS, ObservedRun, RunsRead};
use super::main_verdict::Watch;
use super::shared::{LandRemote, TaskLanding};
use super::watch_clock::{self, RateLimited, WatchClock};

/// What the checks that GitHub reports for a head came to.
pub(crate) enum ReportedGate {
  /// Every reported check's newest run passed, or was skipped or neutral.
  Clear,
  /// The newest run of a check did not pass. `named` names each such check, its conclusion and its run link.
  Failed { named: String },
  /// A check that did not settle within the bound, or no check reported within the start bound. `named` says which.
  Unsettled { named: String },
}

/// Waits for the checks that GitHub reports for `sha`, then judges their newest runs. The wait counts on the watch
/// clock from `watch.since`, as `await_head` does. A read that GitHub's rate limit holds is waited out on that clock.
pub(crate) async fn await_reported<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  sha: &str,
  watch: Watch<'_>,
) -> anyhow::Result<ReportedGate> {
  let mut clock = WatchClock::start(watch.since, watch.cadence.poll)?;
  loop {
    let round = tokio::time::Instant::now();
    let elapsed = clock.ci_elapsed();
    let runs = match remote.observed_runs(ctx, sha).await? {
      RunsRead::Runs(runs) => newest_by_name(runs),
      RunsRead::RateLimited { reset } => {
        if clock.wait_out(reset).await {
          continue;
        }
        let limited = RateLimited::new(format!("the checks of {sha}"), reset)?;
        return Ok(ReportedGate::Unsettled { named: watch_clock::reason(&limited) });
      }
    };
    if runs.is_empty() {
      if elapsed > NOT_STARTED_SECS {
        let named =
          format!("GitHub reports no check of {sha} {elapsed} s after the head's push: the checks have not started");
        return Ok(ReportedGate::Unsettled { named });
      }
    } else {
      let pending: Vec<&str> = runs.iter().filter(|run| is_pending(run)).map(|run| run.name.as_str()).collect();
      if pending.is_empty() {
        return Ok(judge(sha, &runs));
      }
      if elapsed > watch.limit_secs {
        let named =
          format!("the checks of {sha} have not finished within {} s: {}", watch.limit_secs, pending.join(", "));
        return Ok(ReportedGate::Unsettled { named });
      }
    }
    watch_clock::sleep_to_next_check(watch.cadence.check_poll, round).await;
  }
}

/// The newest run of each check name, by check run id. A rerun leaves its older run beside the newer one, and only the
/// newer run is the check's verdict; runs that tie on the newest id all count.
fn newest_by_name(runs: Vec<ObservedRun>) -> Vec<ObservedRun> {
  let mut newest: BTreeMap<String, i64> = BTreeMap::new();
  for run in &runs {
    newest.entry(run.name.clone()).and_modify(|id| *id = (*id).max(run.id)).or_insert(run.id);
  }
  runs.into_iter().filter(|run| newest.get(&run.name) == Some(&run.id)).collect()
}

/// Whether a run has not finished. A check run with no conclusion is queued or running. A check run whose workflow
/// run is still going may have a job that GitHub has not reported yet, so the workflow run's conclusion decides too.
fn is_pending(run: &ObservedRun) -> bool {
  run.conclusion.is_none() || (run.event.is_some() && run.run_conclusion.is_none())
}

/// Judges the newest runs of a head whose checks have all finished: each must have passed, and any that did not refuses
/// the head with its check, conclusion and run link.
fn judge(sha: &str, runs: &[ObservedRun]) -> ReportedGate {
  let failed: Vec<String> = runs
    .iter()
    .filter(|run| !run.conclusion.as_deref().is_some_and(ci_gate::is_green))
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
    return ReportedGate::Clear;
  }
  ReportedGate::Failed {
    named: format!(
      "the checks of {sha} did not pass: {}. Repair each failure, or rerun the failed check if it looks unrelated, \
       then merge again",
      failed.join("; ")
    ),
  }
}
