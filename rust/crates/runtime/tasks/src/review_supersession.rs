//! The startup replay's rule for superseded reviews: a review that a later successful review of its work run supersedes
//! owes no follow-up.

use charliebot_store::{RunKind, RunOutcomeKind, RunRecord, StoreResult};

/// Whether a later successful review of `run`'s work run supersedes `run`. A review that started after `run` is later,
/// as in `follower_of`. That review's follow-up reports the landing as it stands when it ends, and every review of one
/// work run reports under the work run's stable id, so `run`'s follow-up has nothing left to land. A later review that
/// failed does not supersede: its follow-up sends no report while an earlier success stands, so `run` still owes its
/// own. A review that never started has no Success outcome, so it supersedes nothing. An unstarted `run` has no start
/// to be followed, so it is never superseded.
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
    if outcome_of(&other.id)? == Some(RunOutcomeKind::Success) {
      return Ok(true);
    }
  }
  Ok(false)
}
