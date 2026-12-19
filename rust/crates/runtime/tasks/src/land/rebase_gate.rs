//! The queue gate remains the one selected for its queued head.

use super::applicability::{GateApplicability, gate_applicability};
use super::post_merge;
use super::queue_round::{Lane, Round, stopped_record};
use super::record::{QueueEnd, STATE_LANDING_ERROR, write_queued_record};
use crate::land_queue::Claim;

/// Ends the queued round when its rebase changes whether its head holds the required-checks list.
pub(super) async fn stop_if_changed(
  lane: &Lane<'_>,
  claim: &mut Claim,
  round: &Round,
  published: &str,
) -> anyhow::Result<Option<QueueEnd>> {
  let gated_now = matches!(
    gate_applicability(&lane.ctx.repo_path, &lane.ctx.worktree, published, &round.sha).await?,
    GateApplicability::Applies
  );
  if gated_now == lane.gated {
    return Ok(None);
  }

  claim.release().await?;
  let (entered, now) = if lane.gated { ("holds", "does not hold") } else { ("does not hold", "holds") };
  let error = anyhow::anyhow!(
    "{} {entered} dev/required-checks.txt when it entered the landing queue, but after its rebase onto \
     {published} it {now} that list: land again, so that the CI gate judges the head that is written",
    round.sha
  );
  let record = post_merge::errored(stopped_record(lane, round, STATE_LANDING_ERROR), &error);
  if !write_queued_record(&lane.ctx.session_dir, lane.queued, &record)? {
    return Ok(Some(QueueEnd::Superseded));
  }
  Ok(Some(QueueEnd::Record(Box::new(record))))
}
