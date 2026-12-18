//! The landing facts shared by the head gate and the queued write.

use charliebot_services::RuntimeHooks;

use super::record::{LandingRecord, QueueEnd, superseded};
use super::shared::TaskLanding;
use crate::land_queue::{self, Cadence};

/// The context one queued landing shares across its phases.
pub(super) struct Lane<'a> {
  pub(super) ctx: &'a TaskLanding,
  pub(super) registry: &'a RuntimeHooks,
  pub(super) home: &'a std::path::Path,
  /// The landing record `land` wrote for the head: the repository, base and PR of the task.
  pub(super) prev: &'a LandingRecord,
  pub(super) gated: bool,
  pub(super) cadence: Cadence,
  /// The head sha the command was queued for. The session's landing record names it until this write.
  pub(super) queued: &'a str,
}

/// One head sha the turn holder works on: the sha, when its branch was pushed, and its rebase retries.
pub(super) struct Round {
  pub(super) sha: String,
  pub(super) head_pushed_at: Option<String>,
  pub(super) retries: i64,
}

/// Renews the turn's heartbeat when it is due. A refused push keeps the turn while origin still holds its refs at the
/// sha this landing wrote, as `Claim::renew_on` reads them. Otherwise the refs are gone or moved: when a newer landing
/// call replaced the queued landing, the landing is superseded and the turn is released; otherwise the refs were
/// removed under the holder and that is an error.
pub(super) async fn keep_turn_alive(
  lane: &Lane<'_>,
  claim: &mut land_queue::Claim,
  sha: &str,
) -> anyhow::Result<Option<QueueEnd>> {
  let land_queue::Renewal::Removed(err) = claim.renew_if_due(lane.cadence).await? else {
    return Ok(None);
  };
  claim.release().await?;
  if superseded(&lane.ctx.session_dir, lane.queued)? {
    tracing::info!(
      target: "charliebot_tasks",
      holder = %claim.holder,
      error = %err,
      "land_queue_heartbeat_superseded"
    );
    return Ok(Some(QueueEnd::Superseded));
  }
  anyhow::bail!("the landing queue refs of {} were removed while {sha} held the turn: {err}", claim.holder)
}

/// The record of a landing that stops at `state` on the round's head before it writes main.
pub(super) fn stopped_record(lane: &Lane<'_>, round: &Round, state: &str) -> LandingRecord {
  LandingRecord {
    state: state.to_string(),
    repo: lane.ctx.repo.clone(),
    base: lane.prev.base.clone(),
    sha: round.sha.clone(),
    pr_url: lane.prev.pr_url.clone(),
    checks: Vec::new(),
    head_pushed_at: round.head_pushed_at.clone(),
    ci_passed_at: None,
    pushed_at: None,
    rebase_retries: round.retries,
    queue_ref: None,
    base_before: None,
    fix_rounds: lane.prev.fix_rounds,
    prior_write: lane.prev.prior_write.clone(),
    final_step_taken: lane.prev.final_step_taken,
    approved_sha: lane.prev.approved_sha.clone(),
    new_failures: None,
    screenshot_check: lane.prev.screenshot_check.clone(),
    error: None,
  }
}
