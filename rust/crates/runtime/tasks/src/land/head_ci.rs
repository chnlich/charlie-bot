//! The wait for a pull request head's checks before a queued landing writes main.
//!
//! A gated landing writes its head to main and then reads the CI of the commit it wrote (`post_merge::observe`). This
//! wait holds the write until the head's own checks have settled: every check run of the head that is not a push run
//! has concluded, and each required check has a run on the head's events. A push run belongs to a commit on main, which
//! the observation after the write judges. The wait counts from the head's push, as the land watch time limit does: a
//! required check with no run after `NOT_STARTED_SECS`, or a check still unsettled at `TIMEOUT_SECS`, refuses the write
//! and names each unsettled check with its run URL. A check run that cannot be read fails the landing with its error.

use super::ci_gate::{Expectation, NOT_STARTED_SECS, ObservedRun, TIMEOUT_SECS, elapsed_secs};
use super::post_merge;
use super::record::QueueEnd;
use super::shared::{LandRemote, TaskLanding};
use crate::land_queue::Cadence;

/// The checks of a head that have not settled at one read: each required check with no run on the head yet, and each
/// check run not yet concluded, named with its run URL.
struct Unsettled {
  /// Whether a required check has no run on the head yet.
  unregistered: bool,
  named: Vec<String>,
}

impl Unsettled {
  fn of(expectation: &Expectation, runs: &[ObservedRun]) -> Self {
    let unregistered = expectation.missing_on_head(runs);
    let mut named: Vec<String> = unregistered.iter().map(|check| format!("{check} not started")).collect();
    let on_head = |run: &&ObservedRun| run.event.as_deref() != Some("push");
    named.extend(runs.iter().filter(on_head).filter(|run| run.conclusion.is_none()).map(describe));
    Self { unregistered: !unregistered.is_empty(), named }
  }

  /// The read of a head whose check runs the primary rate limit kept from reading: unsettled until a read answers.
  fn unread() -> Self {
    Self { unregistered: false, named: vec!["the check runs, while the primary rate limit is spent".to_string()] }
  }
}

/// A check run that has not concluded, named with its event and its run URL.
fn describe(run: &ObservedRun) -> String {
  let event = run.event.as_deref().unwrap_or("no workflow run");
  let url = run.url.as_deref().unwrap_or("no run URL");
  format!("{} ({event}) {url}", run.name)
}

/// Waits until the checks of the head `sha` have settled, and returns `None` when the write may go ahead. `pushed_at` is
/// the head's push time, from which the bounds count. `renew` runs at each poll, to keep the turn the landing holds; an
/// end that it returns ends the wait with that end.
pub(crate) async fn await_head_checks<R, F>(
  ctx: &TaskLanding,
  remote: &R,
  sha: &str,
  pushed_at: &str,
  cadence: Cadence,
  mut renew: F,
) -> anyhow::Result<Option<QueueEnd>>
where
  R: LandRemote,
  F: AsyncFnMut() -> anyhow::Result<Option<QueueEnd>>,
{
  let expectation = post_merge::expectation_at(ctx, sha).await?;
  loop {
    let elapsed = elapsed_secs(pushed_at)?;
    let unsettled = match remote.observed_runs(ctx, sha).await? {
      Some(runs) => Unsettled::of(&expectation, &runs),
      None => Unsettled::unread(),
    };
    if unsettled.named.is_empty() {
      return Ok(None);
    }
    if elapsed > TIMEOUT_SECS || (unsettled.unregistered && elapsed > NOT_STARTED_SECS) {
      anyhow::bail!(
        "the checks of {sha} have not settled {elapsed} s after the push, so the write is refused: {}",
        unsettled.named.join(", ")
      );
    }
    if let Some(end) = renew().await? {
      return Ok(Some(end));
    }
    tokio::time::sleep(cadence.poll).await;
  }
}
