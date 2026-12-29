//! A burst: one asker's messages in one place, each within 30 minutes of the one before. The pipeline reads a burst as
//! it stood at its as-of time, and the backfill finds each burst from a message sent to the operator.

use std::fmt::{Display, Formatter};

use super::ts::SlackTs;

/// The wait for the operator, in seconds. It is the longest pause inside a burst, the age of its last message at which a
/// burst is due, and the delay from that message to the burst's as-of time. The three are equal so that a burst is
/// complete when it is due. A reply's opening line states the same wait.
pub const WAIT_SECS: i64 = 30 * 60;

/// The read before a message when its burst is traced, in seconds. A burst that reaches the start of this window widens
/// it by as much.
pub const TRACE_WINDOW_SECS: i64 = 3600;

/// The widest trace window a burst is read in, in seconds. A burst that still reaches the start of this window is refused.
pub const MAX_TRACE_WINDOW_SECS: i64 = 24 * 3600;

/// A read's message is not in the conversation the read holds: it was deleted, or the read does not hold it. A read
/// fails with it; the send check reads its draft's message this way and treats the message as gone.
#[derive(Debug)]
pub struct MessageGone {
  pub ts: SlackTs,
}

impl Display for MessageGone {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    write!(f, "message {} is not in its read window", self.ts)
  }
}

impl std::error::Error for MessageGone {}

/// The burst that holds the message at `ts`: the run of `times` around it in which each pause is under the wait. `times`
/// is one asker's messages in order. None when `ts` is not one of them.
pub fn run_of(times: &[SlackTs], ts: SlackTs) -> Option<&[SlackTs]> {
  times
    .chunk_by(|earlier, later| later.within_secs_after(*earlier, WAIT_SECS))
    .find(|run| run.contains(&ts))
}

#[cfg(test)]
mod tests {
  use super::run_of;
  use crate::platforms::slack::auto_reply::ts::SlackTs;

  #[test]
  fn a_burst_runs_while_each_pause_stays_under_the_gap() {
    // Gaps of 900, 1500 and then 2100 seconds: the chain through the first message ends at the third.
    let times = [0, 900, 2400, 4500].map(|secs| SlackTs::from_secs(1_800_000_000 + secs));
    assert_eq!(run_of(&times, times[1]), Some(&times[..3]));
    assert_eq!(run_of(&times, times[3]), Some(&times[3..]));
  }
}
