//! The re-read of a landing's CI when GitHub's rate limit refuses a one-shot read of it, on a commit that main holds.
//!
//! The one-shot reads (`standing::judge`, `delivery::check`, `completion_reread::read`) run in a turn that must not
//! hold its process while a limit lasts. A read that the limit refuses is neither a failure nor a delivery: the record
//! becomes `waiting`, and its error names the commit as on main with its CI unread until the reset. The landing's
//! queued command is registered to start at the reset (`arm_reread`), and that command observes the CI as a queued
//! landing does. A green CI then completes the landing, and a red required check ends it `ci-failed`. A reset past the
//! watch's allowance (`RATE_LIMIT_WAIT`) ends the landing as `ci-timeout`, as the watch ends it.

use time::OffsetDateTime;

use super::ci_gate::RATE_LIMIT_WAIT;
use super::record::{LandingRecord, STATE_CI_TIMEOUT, STATE_WAITING};
use super::shared::TaskLanding;
use super::watch_clock::{self, RateLimited};
use crate::land_queue::{self, Armed, Owner, WAKE_MAX_WAIT_SECS};
use crate::review_text;

/// The record that a refused one-shot read leaves, and the note that names the refusal.
pub(crate) struct Hold {
  /// The record to store: `waiting` with its re-read registered, or `ci-timeout` past the allowance. Its error is `note`.
  pub(crate) record: LandingRecord,
  /// The refusal in words: the commit, the target it is on, and the reset.
  pub(crate) note: String,
}

/// Holds `record`, whose commit main holds, for the re-read that the rate limit `limited` names. The re-read is
/// registered once: a queued command that already serves the commit is kept as it is, unless `from_wake` (see
/// `arm_reread`).
pub(crate) async fn hold(
  ctx: &TaskLanding,
  record: LandingRecord,
  limited: &RateLimited,
  from_wake: bool,
) -> anyhow::Result<Hold> {
  let target = review_text::review_landing_target(&ctx.base_branch);
  let wait = limited.reset - OffsetDateTime::now_utc().unix_timestamp();
  if wait > i64::try_from(RATE_LIMIT_WAIT.as_secs())? {
    let note = format!("{} is merged to {target}, but {}", record.sha, watch_clock::reason(limited));
    let record =
      LandingRecord { state: STATE_CI_TIMEOUT.to_string(), error: Some(note.clone()), queue_ref: None, ..record };
    return Ok(Hold { record, note });
  }
  arm_reread(&ctx.queue_owner(), &record.sha, wait.max(1), from_wake).await?;
  let note = format!("{} is on {target}, and its CI is unread: {limited}; the landing reads it again then", record.sha);
  let record = LandingRecord { state: STATE_WAITING.to_string(), error: Some(note.clone()), queue_ref: None, ..record };
  Ok(Hold { record, note })
}

/// Registers the re-read of the landing of `sha`: the queued command of `sha`, started `wait_secs` from now, at the
/// limit's reset. `Existing` when a queued command already serves `sha`, so a repeat registers no second re-read.
/// `from_wake` names a caller that runs inside that queued command: its own wake stays pending until the command exits,
/// so the command registers its next re-read whatever the pending wakes say.
pub(crate) async fn arm_reread(owner: &Owner, sha: &str, wait_secs: i64, from_wake: bool) -> anyhow::Result<Armed> {
  if !from_wake {
    let wakes = owner.pending().await?;
    if land_queue::queued_command_pending(&wakes, sha) {
      return Ok(Armed::Existing);
    }
  }
  owner.register(&land_queue::landing_wake_message(sha), &reread_cmd(sha, wait_secs), WAKE_MAX_WAIT_SECS).await?;
  Ok(Armed::Registered)
}

/// The command of a re-read: a shell that sleeps `wait_secs`, then runs the queued command. The sleep is taken from the
/// wake's bound, so the command stays within `WAKE_MAX_WAIT_SECS`.
fn reread_cmd(sha: &str, wait_secs: i64) -> String {
  let bound = WAKE_MAX_WAIT_SECS - wait_secs;
  format!("sh -c 'sleep {wait_secs}; timeout {bound} charliebot land queue run --sha {sha}'")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_reread_sleeps_to_the_reset_inside_the_wake_bound() {
    assert_eq!(
      reread_cmd("0123456789abcdef", 42),
      "sh -c 'sleep 42; timeout 14358 charliebot land queue run --sha 0123456789abcdef'"
    );
  }
}
