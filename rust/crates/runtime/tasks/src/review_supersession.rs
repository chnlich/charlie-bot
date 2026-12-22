//! The rules for superseded reviews. `review_superseded` is shared by the live follow-up and the startup replay: a review
//! whose work run has a later review that is live, or that ended without failing, owes no follow-up.
//! `replayed_failure_superseded` adds one rule for the replay alone: a failed review that a later review of its session
//! outlives owes no report.

use charliebot_store::{RunKind, RunOutcomeKind, RunRecord, StoreResult};

/// Whether a later review of `run`'s work run supersedes `run`. A review that started after `run`, or was never
/// started, is later, as in `follower_of`. Such a review supersedes `run` while it is live (launched, not yet ended), and
/// once it ended with a success or an interruption: its own follow-up reports the work as it stands, and every review of
/// one work run reports under the work run's stable id, so `run`'s follow-up would repeat it or report a stale state.
/// A later review that failed supersedes nothing: its follow-up sends no report while an earlier success stands, so
/// `run` still owes its own. A later review that never launched supersedes nothing either: no process of it can end,
/// so `run` would wait on a review that may never run. An unstarted `run` has no start to be followed, so it is never
/// superseded.
pub(crate) fn review_superseded(
  run: &RunRecord,
  run_records: &[RunRecord],
  outcome_of: impl Fn(&str) -> StoreResult<Option<RunOutcomeKind>>,
) -> StoreResult<bool> {
  let Some(own) = run.started_at else {
    return Ok(false);
  };
  for other in run_records {
    if other.kind != RunKind::Review
      || other.id == run.id
      || other.review_of_run_id != run.review_of_run_id
      || other.started_at.is_some_and(|started| started <= own)
    {
      continue;
    }
    let supersedes = match outcome_of(&other.id)? {
      None => other.pid.is_some(),
      Some(outcome) => outcome != RunOutcomeKind::Failed,
    };
    if supersedes {
      return Ok(true);
    }
  }
  Ok(false)
}

/// Whether the startup replay skips a failed `run` because a later review of its session outlives it: a review that
/// started after `run`, or never started, and that is live, ended, or waiting to start. That later review's end, or its
/// replay, carries the task's one report, so `run`'s replay sends no second one. A later review that a stop kept from its
/// start never runs, so it does not count.
pub(crate) fn replayed_failure_superseded(
  run: &RunRecord,
  run_records: &[RunRecord],
  outcome_of: impl Fn(&str) -> StoreResult<Option<RunOutcomeKind>>,
  stop_requested: impl Fn(&str) -> bool,
) -> StoreResult<bool> {
  let Some(own) = run.started_at else {
    return Ok(false);
  };
  for other in run_records {
    if other.kind != RunKind::Review
      || other.id == run.id
      || other.started_at.is_some_and(|started| started <= own)
    {
      continue;
    }
    if outcome_of(&other.id)?.is_some() || other.pid.is_some() || !stop_requested(&other.id) {
      return Ok(true);
    }
  }
  Ok(false)
}
