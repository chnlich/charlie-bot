//! A burst: one asker's messages in one place, each within 30 minutes of the one before. The pipeline reads a burst as
//! it stood at its as-of time, and the backfill finds each burst from a message sent to the operator.

use std::fmt::{Display, Formatter};

use anyhow::Result;

use super::ts::SlackTs;

/// The wait for the operator, in seconds. It is the longest pause inside a burst, the age of its last message at which a
/// burst is due, and the delay from that message to the burst's as-of time. The three are equal so that a burst is
/// complete when it is due. A reply's opening line states the same wait.
pub const WAIT_SECS: i64 = 30 * 60;

/// The read before a message when its burst is traced, in seconds. A burst that reaches the start of this window widens it.
pub const TRACE_WINDOW_SECS: i64 = 3600;

/// The widest trace window a burst is read in, in seconds. A burst that still reaches the start of this window is refused.
pub const MAX_TRACE_WINDOW_SECS: i64 = 24 * 3600;

/// A burst's first message lies within the wait of its read window's start, so a message before the window could still
/// belong to the burst.
#[derive(Debug)]
pub struct ReachesWindowStart {
  pub first: SlackTs,
}

impl Display for ReachesWindowStart {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    write!(f, "the burst at {} starts at the edge of its read window", self.first)
  }
}

impl std::error::Error for ReachesWindowStart {}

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

/// The index of the first message of the burst that holds `times[hit]`. `times` is the asker's messages in order.
pub fn burst_start(times: &[SlackTs], hit: usize) -> usize {
  let mut start = hit;
  while start > 0 && times[start].within_secs_after(times[start - 1], WAIT_SECS) {
    start -= 1;
  }
  start
}

/// The index of the last message of the burst that holds `times[hit]`.
pub fn burst_end(times: &[SlackTs], hit: usize) -> usize {
  let mut end = hit;
  while end + 1 < times.len() && times[end + 1].within_secs_after(times[end], WAIT_SECS) {
    end += 1;
  }
  end
}

/// Fails with `ReachesWindowStart` when a burst's first message lies within the wait of its read window's start. The end
/// of a burst is no such edge: a read whose end is settled is made by `burst_read::read_settled`.
pub fn check_window_start(times: &[SlackTs], start: usize, window_start: SlackTs) -> Result<()> {
  if start == 0 && times[0].within_secs_after(window_start, WAIT_SECS) {
    return Err(ReachesWindowStart { first: times[0] }.into());
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::{ReachesWindowStart, burst_end, burst_start, check_window_start};
  use crate::platforms::slack::auto_reply::ts::SlackTs;

  fn times(secs: &[i64]) -> Vec<SlackTs> {
    secs.iter().map(|secs| SlackTs::from_secs(1_800_000_000 + secs)).collect()
  }

  #[test]
  fn a_burst_runs_while_each_pause_stays_under_the_gap() {
    // Gaps of 900, 1500 and then 2100 seconds: the chain through the first message ends at the third.
    let times = times(&[0, 900, 2400, 4500]);
    assert_eq!((burst_start(&times, 1), burst_end(&times, 1)), (0, 2));
    assert_eq!((burst_start(&times, 3), burst_end(&times, 3)), (3, 3));
  }

  #[test]
  fn a_burst_that_starts_at_the_edge_of_its_window_is_refused() {
    let times = times(&[100, 200]);
    let window_start = SlackTs::from_secs(1_800_000_000);
    let error =
      check_window_start(&times, 0, window_start).expect_err("the burst reaches the edge");
    assert!(error.is::<ReachesWindowStart>());
    let wide = SlackTs::from_secs(1_799_000_000);
    assert!(check_window_start(&times, 0, wide).is_ok());
  }
}
