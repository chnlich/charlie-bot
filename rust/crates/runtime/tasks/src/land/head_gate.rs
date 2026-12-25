//! The gate that a change passes before it enters the landing queue, and that a pull request's merge passes before the
//! CLI queues it. The head is judged by the required list at its commit; a head without `dev/required-checks.txt` is
//! not held by this gate (`applicability`).
//!
//! The gate waits, with no queue entry and no turn, until the pull_request checks of the reviewed head have all
//! concluded. Each check counts by its newest run. A head whose checks are all green enters at once. A head with a
//! failure is compared with the newest main commit whose runs have concluded: a failure that commit also has does not
//! stop the change, and any other failure does. While no commit of main's walk has concluded, the wait holds the head
//! for one (`concluded_wait`). Only a failure that commit lacks waits for the head's base commit, and only while that
//! commit's runs are pending, or while a push check of it that GitHub replaced waits for the run of a later main commit
//! (`replaced::settle`). A check that does not start or does not end within its bound ends the wait with a result that
//! names it. A newest run that GitHub cancelled from outside is judged with the rest of the head first: a head that is
//! still clear then has that job rerun once (`job_rerun`) and waits for the rerun; a job that is cancelled again, or a
//! run that is skipped, holds no verdict and ends the wait. A job that a required check `needs` makes the check's own
//! result provisional while the dependency holds no verdict — cancelled from outside, or ended with no verdict after
//! its rerun — so the head is judged without that result; a clear head then reruns the cancelled dependency once,
//! since GitHub reruns the check's job with it, and a dependency cancelled again ends the wait unsettled the same
//! way. A follower (`ci_gate::Expectation::with_followers`) is waited for and judged like a
//! required check, and passes when its own condition skips it. A result that cannot be read is never a pass.

use anyhow::Context as _;
use tokio::time::Instant;

use super::applicability::{GateApplicability, gate_applicability};
use super::ci_gate::{self, Expectation, NOT_STARTED_SECS, ObservedRun, RunsRead};
use super::concluded_wait::{self, ConcludedWait};
use super::expectation::expectation_at;
use super::history;
use super::job_rerun::{self, Reruns};
use super::main_verdict::{self, ConcludedMain, Failed, Finding, Reds, Watch};
use super::queue_round::{Lane, Round, stopped_record};
use super::record::{
  LandingRecord, NewFailure, QueueEnd, STATE_CI_FAILED, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT,
  STATE_LANDING_ERROR, STATE_WAITING, errored, with_checks, write_queued_record,
};
use super::replaced::{self, Settle};
use super::shared::{LandRemote, TaskLanding, fetch_base, remote_main_tip};
use super::watch_clock::{self, QueueExpired, RateLimited, WatchClock};
use crate::land_queue::{QueueOrder, order_at_front, order_now};
use crate::review_text;

/// What the gate found for a head.
pub(crate) enum HeadGate {
  /// No failure of the head is new. `repairs` is true when the head passes a check that the newest concluded main
  /// commit fails: the change then goes to the front of the queue.
  Clear { repairs: bool },
  /// Failures that the newest concluded main commit lacks, and that the head's base does not hold: each one names its
  /// check and run link. `base` is the main commit they were judged against, the head's base when the gate waited for
  /// it; the refused record keeps it as the base it was judged on.
  Refused { runs: Vec<ObservedRun>, new: Vec<NewFailure>, base: String },
  /// A check that did not settle within its bound. `named` names the checks; `not_started` marks a check that never
  /// registered, as opposed to one that never ended.
  Unsettled { runs: Vec<ObservedRun>, not_started: bool, named: String },
}

/// The pull_request runs of `runs`, the runs a head is judged by: main's own runs of the same commit are not its checks.
fn pull_request_runs(runs: Vec<ObservedRun>) -> Vec<ObservedRun> {
  runs.into_iter().filter(|run| run.event.as_deref() == Some("pull_request")).collect()
}

/// Waits for the pull_request checks of `sha`, then judges its failures against main's newest concluded commit (see the
/// module doc). The wait and the judgment count from the push time in `watch`. A read that GitHub's rate limit holds is
/// waited out on the CI clock, so the limit does not count toward the bound.
pub(crate) async fn await_head<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  sha: &str,
  watch: Watch<'_>,
) -> anyhow::Result<HeadGate> {
  let expectation = expectation_at(ctx, sha).await?;
  let mut clock = WatchClock::start(watch.since, watch.cadence.poll, watch.limit_secs)?;
  let mut reruns = Reruns::new();
  loop {
    let mut runs =
      match await_head_runs(remote, ctx, sha, &expectation, &reruns, &mut clock, watch).await? {
        Ok(runs) => runs,
        Err(gate) => return Ok(gate),
      };
    job_rerun::clear_lone_cancellations(remote, ctx, &expectation, &reruns, &mut clock, &mut runs)
      .await;
    // A cancelled job that a required check needs, and a needed job that ended with no verdict, make the check's own
    // result provisional: GitHub reruns the check's job with the dependency's, so the failure or cancellation the
    // check shows meanwhile is not the head's verdict. The head is judged without those checks' runs.
    let dep_candidates = job_rerun::dependency_candidates(&expectation, &runs, &reruns);
    let ended_deps = job_rerun::dependencies_ended_without_verdict(&expectation, &runs);
    let provisional: Vec<&ObservedRun> = dep_candidates.iter().chain(ended_deps.iter()).collect();
    let judged_storage: Vec<ObservedRun>;
    let judged: &[ObservedRun] = if provisional.is_empty() {
      &runs
    } else {
      judged_storage = runs
        .iter()
        .filter(|run| !provisional.iter().any(|dep| expectation.depends_on(&run.name, &dep.name)))
        .cloned()
        .collect();
      &judged_storage
    };
    let gate = loop {
      match judge_head(remote, ctx, sha, &expectation, judged, &mut clock, watch).await {
        Ok(gate) => break gate,
        Err(error) => match error.downcast::<RateLimited>() {
          Ok(limited) => {
            if !clock.wait_out(limited.reset).await {
              let named = format!(
                "the checks of {sha} could not be judged: {}",
                watch_clock::reason(&limited)
              );
              return Ok(HeadGate::Unsettled { runs, not_started: false, named });
            }
          }
          Err(error) => {
            let named = error.downcast::<QueueExpired>()?.to_string();
            return Ok(HeadGate::Unsettled { runs, not_started: false, named });
          }
        },
      }
    };
    // The judgment saw `judged`, which leaves out the checks a provisional dependency makes wait; the gate still
    // reports every run the head showed.
    let gate = match gate {
      HeadGate::Unsettled { not_started, named, .. } => {
        HeadGate::Unsettled { runs: runs.clone(), not_started, named }
      }
      HeadGate::Refused { new, base, .. } => HeadGate::Refused { runs: runs.clone(), new, base },
      clear => clear,
    };
    // A failure that counts ends the head here, so no cancelled job is rerun past it.
    if !matches!(gate, HeadGate::Clear { .. }) {
      return Ok(gate);
    }
    // A clear head reruns each cancelled dependency once; GitHub reruns the checks that need them with it, so their
    // provisional results are replaced rather than judged.
    if !dep_candidates.is_empty() {
      if let Err(error) = job_rerun::rerun_jobs(remote, ctx, &dep_candidates, &mut reruns).await {
        let limited = error.downcast::<RateLimited>()?;
        if !clock.wait_out(limited.reset).await {
          let named =
            format!("the jobs of {sha} could not be rerun: {}", watch_clock::reason(&limited));
          return Ok(HeadGate::Unsettled { runs, not_started: false, named });
        }
      }
      continue;
    }
    let candidates = job_rerun::rerun_candidates(&expectation, &runs, &reruns);
    if candidates.is_empty() {
      let mut ended = expectation.head_ended_without_verdict(&runs);
      ended.extend(ended_deps.iter().filter_map(ci_gate::ended_without_verdict));
      if ended.is_empty() {
        return Ok(gate);
      }
      let named = format!(
        "the checks of {sha} ended with no verdict: {}. Each holds no verdict: rerun it, then land again.",
        ended.join(", ")
      );
      return Ok(HeadGate::Unsettled { runs, not_started: false, named });
    }
    if let Err(error) = job_rerun::rerun_jobs(remote, ctx, &candidates, &mut reruns).await {
      let limited = error.downcast::<RateLimited>()?;
      if !clock.wait_out(limited.reset).await {
        let named =
          format!("the jobs of {sha} could not be rerun: {}", watch_clock::reason(&limited));
        return Ok(HeadGate::Unsettled { runs, not_started: false, named });
      }
    }
  }
}

/// Waits until the pull_request checks of `sha` have all concluded and returns their runs. `Err` carries the gate that
/// ends the wait: a check that never started, or one still unsettled at the bound. A job this wait has rerun holds the
/// wait until its new run is listed.
pub(super) async fn await_head_runs<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  sha: &str,
  expectation: &Expectation,
  reruns: &Reruns,
  clock: &mut WatchClock,
  watch: Watch<'_>,
) -> anyhow::Result<Result<Vec<ObservedRun>, HeadGate>> {
  loop {
    let round = Instant::now();
    let runs = match remote.observed_runs(ctx, sha).await? {
      RunsRead::Runs(runs) => pull_request_runs(runs),
      RunsRead::RateLimited { reset } => {
        if clock.wait_out(reset).await {
          continue;
        }
        return Ok(Err(rate_limited_gate(sha, reset)?));
      }
    };
    let read_jobs = |url: String| async move { remote.run_jobs(ctx, &url).await };
    let noted = match clock.note(read_jobs, expectation, sha, &runs).await {
      Ok(noted) => noted,
      Err(error) => match error.downcast::<RateLimited>() {
        Ok(limited) => {
          if clock.wait_out(limited.reset).await {
            continue;
          }
          let named = watch_clock::reason(&limited);
          return Ok(Err(HeadGate::Unsettled { runs, not_started: false, named }));
        }
        Err(error) => {
          let named = error.downcast::<QueueExpired>()?.to_string();
          return Ok(Err(HeadGate::Unsettled { runs, not_started: false, named }));
        }
      },
    };
    let elapsed = clock.ci_elapsed(noted);
    let missing = expectation.head_missing(&runs);
    let running = expectation.head_running(&runs);
    let rerunning = job_rerun::rerun_pending(&runs, reruns);
    let dependencies = job_rerun::dependencies_running(expectation, &runs);
    if missing.is_empty() && running.is_empty() && rerunning.is_empty() && dependencies.is_empty() {
      return Ok(Ok(runs));
    }
    if !missing.is_empty() && elapsed > NOT_STARTED_SECS {
      let named = format!(
        "the checks of {sha} have not started {elapsed} s after the head's push: {}",
        missing.join(", ")
      );
      return Ok(Err(HeadGate::Unsettled { runs, not_started: true, named }));
    }
    if elapsed > watch.limit_secs {
      let awaited = missing
        .into_iter()
        .chain(running)
        .chain(rerunning)
        .chain(dependencies)
        .collect::<Vec<_>>()
        .join(", ");
      let named =
        format!("the checks of {sha} have not finished within {} s: {awaited}", watch.limit_secs);
      return Ok(Err(HeadGate::Unsettled { runs, not_started: false, named }));
    }
    watch_clock::sleep_to_next_check(watch.cadence.check_poll, round).await;
  }
}

/// The unsettled result of a read that GitHub's rate limit holds past the watch's allowance.
fn rate_limited_gate(sha: &str, reset: i64) -> anyhow::Result<HeadGate> {
  let limited = RateLimited::new(format!("the checks of {sha}"), reset)?;
  Ok(HeadGate::Unsettled {
    runs: Vec::new(),
    not_started: false,
    named: watch_clock::reason(&limited),
  })
}

/// Judges the failures of a head whose checks have all concluded: against main's newest concluded commit, and, when that
/// commit lacks a failure, against the head's base. A read of main that GitHub's rate limit holds is the `RateLimited`
/// error, which the caller waits out before it judges again.
async fn judge_head<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  sha: &str,
  expectation: &Expectation,
  runs: &[ObservedRun],
  clock: &mut WatchClock,
  watch: Watch<'_>,
) -> anyhow::Result<HeadGate> {
  let findings = main_verdict::findings(remote, ctx, expectation, runs).await?;
  let published = review_text::review_published_branch(&ctx.base_branch);
  let tip = remote_main_tip(&ctx.worktree, published).await?;
  fetch_base(&ctx.worktree, published).await?;
  if findings.is_empty() {
    // A green head enters the queue at once: main's newest concluded commit only tells whether the head repairs one of
    // its failures, so nothing is waited for here.
    let repairs = match main_verdict::concluded_main(remote, ctx, &tip, expectation, None).await? {
      ConcludedMain::Found { reds, .. } => main_verdict::repairs(&reds, runs, &findings),
      ConcludedMain::NoneConcluded { .. } => false,
    };
    return Ok(HeadGate::Clear { repairs });
  }
  let (commit, reds) = match concluded_wait::await_concluded(
    remote,
    ctx,
    &tip,
    expectation,
    clock,
    watch,
  )
  .await?
  {
    ConcludedWait::Found { commit, reds } => (commit, reds),
    ConcludedWait::Pending { pending } => {
      let named = format!(
        "none of main's last {} commits with a required-checks list has concluded its runs within {} s, so the failures \
         {} of {sha} have no comparison: the tip {tip} waits on {}. Land again once they finish.",
        main_verdict::MAIN_WALK,
        watch.limit_secs,
        finding_names(&findings),
        pending.join(", ")
      );
      return Ok(HeadGate::Unsettled { runs: runs.to_vec(), not_started: false, named });
    }
  };
  let verdict = main_verdict::classify(&findings, &reds);
  main_verdict::report_ignored(sha, &verdict);
  if verdict.new.is_empty() {
    return Ok(HeadGate::Clear { repairs: main_verdict::repairs(&reds, runs, &findings) });
  }
  // A failure that the concluded commit lacks may come from a later commit that the head already holds. Only then does
  // the gate wait, and only for the head's base commit while its runs are pending.
  let base = history::merge_base(&ctx.worktree, sha, &tip).await?;
  if base != commit && history::is_ancestor(&ctx.worktree, &commit, &base).await? {
    return match await_base(remote, ctx, &base, clock, watch).await? {
      BaseRead::Pending { pending } => {
        let named = format!(
          "the runs of the head's base {base} have not finished within {} s, so the failures {} of {sha} are not judged \
           against them: the base waits on {}. Land again once they finish.",
          watch.limit_secs,
          failure_names(&verdict.new),
          pending.join(", ")
        );
        Ok(HeadGate::Unsettled { runs: runs.to_vec(), not_started: false, named })
      }
      BaseRead::Settled(base_reds) => {
        let mut base_verdict = main_verdict::classify(&findings, &base_reds);
        base_verdict.ignored.retain(|ignored| !verdict.ignored.contains(ignored));
        main_verdict::report_ignored(sha, &base_verdict);
        if !base_verdict.new.is_empty() {
          return Ok(HeadGate::Refused { runs: runs.to_vec(), new: base_verdict.new, base });
        }
        Ok(HeadGate::Clear { repairs: main_verdict::repairs(&base_reds, runs, &findings) })
      }
    };
  }
  Ok(HeadGate::Refused { runs: runs.to_vec(), new: verdict.new, base: commit })
}

/// The failures a result names: each check, with its test when the failure names one.
fn failure_names(new: &[NewFailure]) -> String {
  new
    .iter()
    .map(|failure| match &failure.test {
      Some(test) => format!("{} ({test})", failure.check),
      None => match &failure.step {
        Some(step) => format!("{} (step: {step})", failure.check),
        None => failure.check.clone(),
      },
    })
    .collect::<Vec<_>>()
    .join(", ")
}

/// The failures of a head's findings, named as `failure_names` names them.
fn finding_names(findings: &[Finding]) -> String {
  findings
    .iter()
    .map(|finding| match &finding.failed {
      Some(Failed::Test(test)) => format!("{} ({})", finding.check, test.name),
      Some(Failed::Step(step, _)) => format!("{} (step: {step})", finding.check),
      None => finding.check.clone(),
    })
    .collect::<Vec<_>>()
    .join(", ")
}

/// The reds of a head's base commit, read once its runs have concluded, or the runs still pending at the bound.
pub(super) enum BaseRead {
  Settled(Reds),
  Pending { pending: Vec<String> },
}

/// Reads the base commit's runs, waiting while they are pending until the bound that `watch` counts from the push. A
/// read that GitHub's rate limit holds is waited out on the same clock; past the allowance the base counts as pending.
/// A check that the base replaced has its verdict in the later commit of main that ran it (`replaced::settle`).
pub(super) async fn await_base<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  base: &str,
  clock: &mut WatchClock,
  watch: Watch<'_>,
) -> anyhow::Result<BaseRead> {
  let expectation = expectation_at(ctx, base).await?;
  loop {
    let round = Instant::now();
    let (pending, noted) = match remote.observed_runs(ctx, base).await? {
      RunsRead::Runs(runs) => {
        let read_jobs = |url: String| async move { remote.run_jobs(ctx, &url).await };
        let noted = clock.note(read_jobs, &expectation, base, &runs).await?;
        let unfinished = expectation.unfinished_on_main(&runs);
        let pending = if !unfinished.is_empty() {
          unfinished
        } else {
          match replaced::settle(remote, ctx, base, &expectation, &runs, clock).await? {
            Settle::Settled(verdicts) => {
              let verdict_runs = replaced::with_verdict_runs(&runs, &verdicts);
              return Ok(BaseRead::Settled(
                main_verdict::reds(remote, ctx, &expectation, &verdict_runs).await?,
              ));
            }
            Settle::Waiting { pending } => pending,
          }
        };
        (pending, noted)
      }
      RunsRead::RateLimited { reset } => {
        if clock.wait_out(reset).await {
          continue;
        }
        return Ok(BaseRead::Pending {
          pending: vec![format!("the runs of {base}, while GitHub's rate limit holds them")],
        });
      }
    };
    if clock.ci_elapsed(noted) > watch.limit_secs {
      return Ok(BaseRead::Pending { pending });
    }
    watch_clock::sleep_to_next_check(watch.cadence.check_poll, round).await;
  }
}

/// The queue order of a queued landing's head, read after its gate. A gate that stops the head returns the record that
/// ends the queued command instead: that record replaces `waiting`.
pub(crate) async fn queue_order<R: LandRemote>(
  lane: &Lane<'_>,
  round: &Round,
  start_sha: &str,
  remote: &R,
) -> anyhow::Result<Result<QueueOrder, QueueEnd>> {
  // The head is judged before it enters the queue: the wait holds no entry and no turn, so other landings proceed.
  if !lane.gated {
    return Ok(Ok(order_now()?));
  }
  let ctx = lane.ctx;
  let since = round.head_pushed_at.as_deref().context("the round names no push time")?;
  let watch = Watch { since, cadence: lane.cadence, limit_secs: ci_gate::TIMEOUT_SECS };
  let gate = match await_head(remote, ctx, &round.sha, watch).await {
    Ok(gate) => gate,
    Err(error) => {
      let record = errored(stopped_record(lane, round, STATE_LANDING_ERROR), &error);
      return Ok(Err(gate_stop(ctx, start_sha, record)?));
    }
  };
  let record = match gate {
    HeadGate::Clear { repairs: false } => return Ok(Ok(order_now()?)),
    HeadGate::Clear { repairs: true } => return Ok(Ok(order_at_front())),
    HeadGate::Refused { runs, new, base } => {
      let record = with_checks(stopped_record(lane, round, STATE_WAITING), STATE_CI_FAILED, &runs);
      LandingRecord { new_failures: Some(new), base_before: Some(base), ..record }
    }
    HeadGate::Unsettled { runs, not_started, named } => {
      unsettled(lane, round, &runs, not_started, named)
    }
  };
  Ok(Err(gate_stop(ctx, start_sha, record)?))
}

/// The record of a queued head whose gate did not settle within its bound: its state names the check that never started
/// or never concluded, and `named` gives the reason.
fn unsettled(
  lane: &Lane<'_>,
  round: &Round,
  runs: &[ObservedRun],
  not_started: bool,
  named: String,
) -> LandingRecord {
  let state = if not_started { STATE_CI_NOT_STARTED } else { STATE_CI_TIMEOUT };
  let record = with_checks(stopped_record(lane, round, STATE_WAITING), state, runs);
  LandingRecord { error: Some(named), ..record }
}

/// Ends a queued command that the gate stopped before the queue: its record replaces `waiting` and names the cause.
fn gate_stop(
  ctx: &TaskLanding,
  start_sha: &str,
  record: LandingRecord,
) -> anyhow::Result<QueueEnd> {
  if !write_queued_record(&ctx.session_dir, start_sha, &record)? {
    return Ok(QueueEnd::Superseded);
  }
  Ok(QueueEnd::Record(Box::new(record)))
}

/// The gate's result for a pull request that the CLI queues: the same judgment as a queued landing gives its head.
pub enum PrHeadGate {
  /// The head is not held by the gate: it holds no `dev/required-checks.txt`, so its merge reads no check.
  NotHeld,
  /// The head passes; `repairs` puts the merge at the front of the queue.
  Clear { repairs: bool },
  /// Failures that the newest concluded main commit lacks, and that the head's base does not hold.
  Refused { new: Vec<NewFailure> },
  /// A check that did not settle within its bound, named.
  Unsettled { named: String },
}

/// The judgment of `pr_head_gate` over any remote: the head's gate, as a pull request's merge reports it. A head
/// that the gate does not hold reads no check. A read that fails is an error.
pub(crate) async fn judge_pr_head<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  sha: &str,
  watch: Watch<'_>,
) -> anyhow::Result<PrHeadGate> {
  if gate_applicability(&ctx.repo_path, &ctx.worktree, &ctx.base_branch, sha).await?
    == GateApplicability::NotApplicable
  {
    return Ok(PrHeadGate::NotHeld);
  }
  Ok(match await_head(remote, ctx, sha, watch).await? {
    HeadGate::Clear { repairs } => PrHeadGate::Clear { repairs },
    HeadGate::Refused { new, .. } => PrHeadGate::Refused { new },
    HeadGate::Unsettled { named, .. } => PrHeadGate::Unsettled { named },
  })
}

#[cfg(test)]
mod tests {
  use std::cell::{Cell, RefCell};
  use std::path::Path;
  use std::time::Duration;

  use serde_json::{Value, json};
  use tokio::time::Instant;

  use super::*;
  use crate::github_api::{EtagCache, GhOutput};
  use crate::land::failure_key::JobFailures;
  use crate::land::shared::{ResolvedPrText, now_rfc3339};
  use crate::land_queue::Cadence;

  const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

  /// One pull_request check of `SHA`, which concludes at `done_at` on the tokio clock. Each read takes `latency`, and its
  /// reads go through `join_runs`, where every `gh` process they start is counted.
  struct OneCheck {
    done_at: Instant,
    latency: Duration,
    cache: EtagCache,
    reads: RefCell<Vec<Instant>>,
    gh_starts: Cell<usize>,
  }

  impl LandRemote for OneCheck {
    async fn observed_runs(&self, _ctx: &TaskLanding, sha: &str) -> anyhow::Result<RunsRead> {
      self.reads.borrow_mut().push(Instant::now());
      tokio::time::sleep(self.latency).await;
      let done = Instant::now() >= self.done_at;
      let run = |args: Vec<String>| {
        self.gh_starts.set(self.gh_starts.get() + 1);
        std::future::ready(Ok(answer(&args, done)))
      };
      ci_gate::join_runs(&run, &self.cache, "acme/widgets", sha, &[]).await
    }

    async fn run_jobs(
      &self,
      _ctx: &TaskLanding,
      _jobs_url: &str,
    ) -> anyhow::Result<ci_gate::PagedRead> {
      unreachable!("the check started before the push, so the wait reads no jobs")
    }

    async fn job_annotations(
      &self,
      _ctx: &TaskLanding,
      _run: &ObservedRun,
    ) -> anyhow::Result<ci_gate::PagedRead> {
      unreachable!("the wait reads only the check runs")
    }

    async fn failing_tests(
      &self,
      _ctx: &TaskLanding,
      _run: &ObservedRun,
    ) -> anyhow::Result<Option<JobFailures>> {
      unreachable!("the wait reads only the check runs")
    }

    async fn job_log(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<String> {
      unreachable!("the wait reads only the check runs")
    }

    async fn failed_steps(
      &self,
      _ctx: &TaskLanding,
      _run: &ObservedRun,
    ) -> anyhow::Result<Vec<String>> {
      unreachable!("the wait reads only the check runs")
    }

    async fn close_task_prs(
      &self,
      _ctx: &TaskLanding,
      _published: &str,
      _sha: &str,
    ) -> anyhow::Result<()> {
      unreachable!("the wait reads only the check runs")
    }

    async fn ready_pr(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<()> {
      unreachable!("the wait reads only the check runs")
    }

    async fn rerun_job(&self, _ctx: &TaskLanding, _run: &ObservedRun) -> anyhow::Result<()> {
      unreachable!("the wait reads only the check runs")
    }

    async fn pr_text(&self, _ctx: &TaskLanding, _pr_url: &str) -> anyhow::Result<ResolvedPrText> {
      unreachable!("the wait reads only the check runs")
    }
  }

  /// GitHub's answer to a read of the check list or the workflow runs of `SHA`, in the state the check is in. A caller
  /// that sends the ETag of that state gets a 304, which still starts a process.
  fn answer(args: &[String], done: bool) -> GhOutput {
    let (name, body) = if args.iter().any(|arg| arg.contains("check-runs")) {
      ("check-runs", check_list(done))
    } else {
      ("actions/runs", workflow_list(done))
    };
    let etag = format!("\"{name}-{done}\"");
    let sent = args.windows(2).find(|pair| pair[0] == "-H").map(|pair| pair[1].as_str());
    if sent == Some(format!("If-None-Match: {etag}").as_str()) {
      let stdout = format!("HTTP/2.0 304 Not Modified\r\netag: {etag}\r\n\r\n").into_bytes();
      return GhOutput { success: false, stdout, stderr: String::new() };
    }
    let stdout = format!("HTTP/2.0 200 OK\r\netag: {etag}\r\n\r\n{body}").into_bytes();
    GhOutput { success: true, stdout, stderr: String::new() }
  }

  fn check_list(done: bool) -> String {
    let (status, conclusion, completed_at) = if done {
      ("completed", json!("success"), json!("2026-12-16T00:30:00Z"))
    } else {
      ("in_progress", Value::Null, Value::Null)
    };
    json!({ "check_runs": [{
      "id": 21, "name": "rust-test", "status": status, "conclusion": conclusion, "completed_at": completed_at,
      "html_url": "https://runs/rust-test", "started_at": "2026-12-16T00:00:00Z", "check_suite": { "id": 11 }
    }] })
    .to_string()
  }

  fn workflow_list(done: bool) -> String {
    let conclusion = if done { json!("success") } else { Value::Null };
    json!({ "workflow_runs": [{
      "id": 100, "check_suite_id": 11, "event": "pull_request", "conclusion": conclusion,
      "jobs_url": "https://api.github.com/repos/acme/widgets/actions/runs/100/jobs"
    }] })
    .to_string()
  }

  /// Waits on the one check of `SHA`, which concludes `done_after` into the wait, with the given check interval and read
  /// latency. Returns the times of the wait's reads on the tokio clock and the `gh` processes they started.
  async fn wait_on_one_check(
    check_poll: Duration,
    latency: Duration,
    done_after: Duration,
  ) -> (Vec<Instant>, usize) {
    let remote = OneCheck {
      done_at: Instant::now() + done_after,
      latency,
      cache: EtagCache::default(),
      reads: RefCell::new(Vec::new()),
      gh_starts: Cell::new(0),
    };
    let ctx = TaskLanding::for_pull_request(Path::new("."), "acme/widgets", "main");
    let expectation = Expectation::of(
      &["rust-test".to_string()],
      &[ci_gate::WorkflowJobs {
        path: ".github/workflows/ci.yml".to_string(),
        events: vec!["pull_request".to_string()],
        jobs: vec!["rust-test".to_string()],
        needs: std::collections::BTreeMap::new(),
      }],
    )
    .expect("the expectation");
    let since = now_rfc3339();
    let cadence =
      Cadence { poll: Duration::from_secs(30), check_poll, beat: Duration::from_secs(60) };
    let watch = Watch { since: &since, cadence, limit_secs: ci_gate::TIMEOUT_SECS };
    let mut clock =
      WatchClock::start(watch.since, watch.cadence.poll, watch.limit_secs).expect("the clock");
    let outcome =
      await_head_runs(&remote, &ctx, SHA, &expectation, &Reruns::new(), &mut clock, watch)
        .await
        .expect("the wait reads the checks");
    assert!(outcome.is_ok(), "the check concluded, so the wait returns its runs");
    (remote.reads.into_inner(), remote.gh_starts.get())
  }

  /// The times between the reads of a wait.
  fn gaps(reads: &[Instant]) -> Vec<Duration> {
    reads.windows(2).map(|pair| pair[1] - pair[0]).collect()
  }

  /// A check that runs 30 minutes is read every 120 s, and the read that first sees it concluded ends the wait. That
  /// wait starts 32 `gh` processes in 16 reads. The rounds stay 120 s apart when a read takes 5 s, because the wait
  /// sleeps out the rest of each interval. The 30 s interval the wait replaces started 122 in 61 reads.
  #[tokio::test(start_paused = true)]
  async fn a_waiting_landing_reads_its_checks_every_120_seconds() {
    let thirty_minutes = Duration::from_secs(30 * 60);
    let (reads, starts) =
      wait_on_one_check(Duration::from_secs(120), Duration::ZERO, thirty_minutes).await;
    assert_eq!(gaps(&reads), vec![Duration::from_secs(120); 15]);
    assert_eq!((reads.len(), starts), (16, 32));
    let slow = Duration::from_secs(5);
    let (slow_reads, slow_starts) =
      wait_on_one_check(Duration::from_secs(120), slow, thirty_minutes).await;
    assert_eq!(gaps(&slow_reads), vec![Duration::from_secs(120); 15]);
    assert_eq!((slow_reads.len(), slow_starts), (16, 32));
    let (before, before_starts) =
      wait_on_one_check(Duration::from_secs(30), Duration::ZERO, thirty_minutes).await;
    assert_eq!((before.len(), before_starts), (61, 122));
  }
}
