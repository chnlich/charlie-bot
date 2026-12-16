//! The CI clock of a landing's watch, and the rate-limited reads that the watch waits out.
//!
//! The watch bounds the CI wait from the push: a required check with no run past `NOT_STARTED_SECS`, or a check still
//! unsettled past `TIMEOUT_SECS`, ends it. A rate-limited read says nothing about the CI, so the clock does not count
//! the time that a limit holds the reads. A read that GitHub's rate limit refuses is the `RateLimited` error: `observe`
//! waits for the reset that GitHub names, on this clock, and then makes its pass again. The total time that rate limits
//! may hold one watch is bounded by `RATE_LIMIT_WAIT`, one primary quota window: a reset beyond that allowance ends the
//! watch with `reason`.

use std::time::Duration;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::ci_gate::{ObservedRun, RunsRead};

/// The longest total time that rate limits may hold one watch: one primary quota window.
pub(crate) const RATE_LIMIT_WAIT: Duration = Duration::from_secs(3600);

/// A read that GitHub's rate limit refused. The read may be made again at `reset`, an epoch second.
#[derive(Debug)]
pub(crate) struct RateLimited {
  /// The read the limit holds, as a noun phrase such as "the checks of <sha>".
  read: String,
  /// The epoch second at which the limit lifts.
  pub(crate) reset: i64,
  /// The instant at which the limit lifts, as an RFC 3339 time.
  at: String,
}

impl RateLimited {
  /// The refusal of `read` that a limit holds until `reset`, an epoch second.
  pub(crate) fn new(read: String, reset: i64) -> anyhow::Result<Self> {
    let at = until(reset)?;
    Ok(Self { read, reset, at })
  }
}

impl std::fmt::Display for RateLimited {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "GitHub's rate limit holds {} until {}", self.read, self.at)
  }
}

impl std::error::Error for RateLimited {}

/// The check runs of `commit` from a read of them, or the `RateLimited` error that a rate limit on the read is.
pub(crate) fn runs_of(read: RunsRead, commit: &str) -> anyhow::Result<Vec<ObservedRun>> {
  match read {
    RunsRead::Runs(runs) => Ok(runs),
    RunsRead::RateLimited { reset } => Err(RateLimited::new(format!("the checks of {commit}"), reset)?.into()),
  }
}

/// The CI clock of one watch: its push time, the time that rate limits have held it, and the poll cadence.
pub(crate) struct WatchClock {
  pushed_at: OffsetDateTime,
  limited: Duration,
  poll: Duration,
}

impl WatchClock {
  /// A clock that counts from `pushed_at`, an RFC 3339 push time, and waits at least one `poll` on each rate limit.
  pub(crate) fn start(pushed_at: &str, poll: Duration) -> anyhow::Result<Self> {
    let pushed_at = OffsetDateTime::parse(pushed_at, &Rfc3339)
      .map_err(|error| anyhow::anyhow!("{pushed_at} is not RFC 3339: {error}"))?;
    Ok(Self { pushed_at, limited: Duration::ZERO, poll })
  }

  /// The whole seconds of CI time since the push: the wall time less the time that rate limits held the reads.
  pub(crate) fn ci_elapsed(&self) -> i64 {
    let wall = (OffsetDateTime::now_utc() - self.pushed_at).whole_seconds();
    wall - i64::try_from(self.limited.as_secs()).expect("the rate-limited seconds fit an i64")
  }

  /// Plans the wait for a rate limit that holds a read until `reset`, an epoch second, and counts the wait as
  /// rate-limited time. The wait runs to the reset, and lasts at least one poll. `None` when the wait would take the
  /// rate-limited time past `RATE_LIMIT_WAIT`; nothing is counted then.
  pub(crate) fn plan(&mut self, reset: i64) -> Option<Duration> {
    let until_reset = (reset - OffsetDateTime::now_utc().unix_timestamp()).max(0);
    let wait =
      Duration::from_secs(u64::try_from(until_reset).expect("a clamped second count is not negative")).max(self.poll);
    if self.limited + wait > RATE_LIMIT_WAIT {
      return None;
    }
    self.limited += wait;
    Some(wait)
  }

  /// Waits out a rate limit that holds a read until `reset`. `false` when the watch's allowance cannot cover the wait.
  pub(crate) async fn wait_out(&mut self, reset: i64) -> bool {
    match self.plan(reset) {
      Some(wait) => {
        tokio::time::sleep(wait).await;
        true
      }
      None => false,
    }
  }
}

/// The rate-limited time that one landing step's own reads may wait in total. A step that makes a read outside a watch,
/// such as a PR read before the turn, waits out a limit on it the way a watch does, within `RATE_LIMIT_WAIT`.
#[derive(Default)]
pub(crate) struct ReadWait {
  waited: Duration,
}

impl ReadWait {
  /// Waits until the rate limit that holds `read` lifts at `reset`, an epoch second, and at least one second on. The
  /// `RateLimited` error when the waits so far with this one would pass `RATE_LIMIT_WAIT`.
  pub(crate) async fn wait_out(&mut self, read: &str, reset: i64) -> anyhow::Result<()> {
    let wait = Duration::from_secs(u64::try_from((reset - OffsetDateTime::now_utc().unix_timestamp()).max(1))?);
    if self.waited + wait > RATE_LIMIT_WAIT {
      return Err(RateLimited::new(read.to_string(), reset)?.into());
    }
    self.waited += wait;
    tokio::time::sleep(wait).await;
    Ok(())
  }
}

/// The RFC 3339 time at which the rate limit that GitHub named by `reset`, an epoch second, lifts.
pub(crate) fn until(reset: i64) -> anyhow::Result<String> {
  Ok(OffsetDateTime::from_unix_timestamp(reset)?.format(&Rfc3339)?)
}

/// The reason a watch gives when the rate limit that holds a read is past its allowance.
pub(crate) fn reason(limited: &RateLimited) -> String {
  format!("{limited}, past the {} s the watch allows", RATE_LIMIT_WAIT.as_secs())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The RFC 3339 time `secs` seconds before now.
  fn seconds_ago(secs: i64) -> String {
    (OffsetDateTime::now_utc() - time::Duration::seconds(secs)).format(&Rfc3339).expect("the time formats")
  }

  #[test]
  fn a_limit_is_waited_out_to_its_reset_and_left_out_of_the_ci_time() {
    let mut clock = WatchClock::start(&seconds_ago(100), Duration::from_millis(5)).expect("the push time parses");
    let wait = clock.plan(OffsetDateTime::now_utc().unix_timestamp() + 30).expect("30 s is within the allowance");
    assert!((Duration::from_secs(29)..=Duration::from_secs(30)).contains(&wait), "{wait:?}");
    assert!(
      (65..=75).contains(&clock.ci_elapsed()),
      "100 s of wall time less about 30 s limited: {}",
      clock.ci_elapsed()
    );
  }

  #[test]
  fn a_limit_past_the_allowance_is_not_waited_for_and_counts_nothing() {
    let mut clock = WatchClock::start(&seconds_ago(100), Duration::from_millis(5)).expect("the push time parses");
    let far = OffsetDateTime::now_utc().unix_timestamp() + 7200;
    assert_eq!(clock.plan(far), None);
    assert!(clock.plan(OffsetDateTime::now_utc().unix_timestamp() + 60).is_some(), "nothing was counted");
  }

  #[tokio::test]
  async fn a_read_wait_past_the_allowance_is_the_rate_limit_error_with_its_reset() {
    let mut waits = ReadWait::default();
    let reset = OffsetDateTime::now_utc().unix_timestamp() + 2 * RATE_LIMIT_WAIT.as_secs() as i64;
    let error = waits.wait_out("the checks of abc", reset).await.expect_err("the wait is past the allowance");
    let limited = error.downcast::<RateLimited>().expect("the error is the rate limit");
    assert_eq!(limited.reset, reset);
  }
}
