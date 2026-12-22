//! The wait that a failing head takes for main's newest concluded commit.
//!
//! A head with a failure is judged against the newest commit of main's walk whose runs have all concluded. When none of
//! the walk has concluded, the failure has no comparison yet, and the wait holds the head until one does. It polls at
//! `check_poll` and waits out rate limits as `await_base` does, and it counts its bound on the head's watch clock, which
//! pauses while a required check of the walk waits for a runner. The walk is read again from the tip that the judgment
//! pinned on each poll, so nothing is kept between polls.

use tokio::time::Instant;

use super::ci_gate::Expectation;
use super::main_verdict::{self, ConcludedMain, Reds, Watch};
use super::shared::{LandRemote, TaskLanding};
use super::watch_clock::{self, QueueExpired, RateLimited, WatchClock};

/// What the wait ended with: the newest concluded commit of the walk with its reds, or the pending runs of the walk when
/// the wait ended with none concluded.
pub(crate) enum ConcludedWait {
  Found { commit: String, reds: Reds },
  Pending { pending: Vec<String> },
}

/// Waits until one commit of the walk from `tip` has concluded, and returns it. A rate limit on a read is waited out on
/// `clock`; past the allowance, the wait ends as pending with the limit's reason. A walk whose queued runs have waited
/// past the queue bound ends as pending with that reason. Once the CI time passes `watch.limit_secs` with no commit
/// concluded, the wait ends as pending with the walk's pending runs.
pub(crate) async fn await_concluded<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  tip: &str,
  head: &Expectation,
  clock: &mut WatchClock,
  watch: Watch<'_>,
) -> anyhow::Result<ConcludedWait> {
  loop {
    let round = Instant::now();
    let (pending, noted) =
      match main_verdict::concluded_main(remote, ctx, tip, head, Some(clock)).await {
        Ok(ConcludedMain::Found { commit, reds }) => {
          return Ok(ConcludedWait::Found { commit, reds });
        }
        Ok(ConcludedMain::NoneConcluded { pending, noted }) => (pending, noted),
        Err(error) => match error.downcast::<RateLimited>() {
          Ok(limited) => {
            if clock.wait_out(limited.reset).await {
              continue;
            }
            return Ok(ConcludedWait::Pending { pending: vec![watch_clock::reason(&limited)] });
          }
          Err(error) => {
            let expired = error.downcast::<QueueExpired>()?;
            return Ok(ConcludedWait::Pending { pending: vec![expired.to_string()] });
          }
        },
      };
    // A walk that read no commit's runs has no run to wait for: the pinned tip holds no required list.
    if noted.is_none_or(|noted| clock.ci_elapsed(noted) > watch.limit_secs) {
      return Ok(ConcludedWait::Pending { pending });
    }
    watch_clock::sleep_to_next_check(watch.cadence.check_poll, round).await;
  }
}
