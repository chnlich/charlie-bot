//! The wait for GitHub's rate limit. A refusal that says when the limit lifts is waited out, and
//! the request is sent again. The wait of one read is bounded: a wait past the bound is an error,
//! so the message that needed the read stays undecided.

#[cfg(test)]
use std::cell::RefCell;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use charliebot_core::github_rest::{RATE_LIMIT_REMAINING_HEADER, RATE_LIMIT_RESET_HEADER};
use http::{HeaderMap, StatusCode};

/// The longest total wait one GitHub read spends on rate limits. A message whose wait is longer is
/// decided by a later run.
pub const RATE_LIMIT_WAIT_BOUND: Duration = Duration::from_secs(120);

/// The wait that a GitHub refusal asks for, when the refusal is for the rate limit: the
/// `retry-after` seconds, or else the time to `x-ratelimit-reset` once `x-ratelimit-remaining` is
/// 0. It is at least one second, so a refusal never spins.
pub fn wait_asked(status: StatusCode, headers: &HeaderMap) -> Option<Duration> {
  wait_from(status, headers, now_epoch())
}

/// Adds the `asked` wait to the `spent` wait of one read, and sleeps for it. A wait past the bound
/// is an error, and it is not slept.
pub async fn wait(path: &str, asked: Duration, spent: Duration) -> Result<Duration> {
  let total = spent + asked;
  if total > RATE_LIMIT_WAIT_BOUND {
    bail!(
      "GitHub rate limit on {path}: the limit lifts after {asked:?}, past the {RATE_LIMIT_WAIT_BOUND:?} bound"
    );
  }
  sleep_for(asked).await;
  Ok(total)
}

/// Sleeps for one wait. A unit test records the wait instead, so it does not spend the real seconds
/// that GitHub asked for, and the test reads them back with `recorded_waits`.
#[cfg(not(test))]
async fn sleep_for(asked: Duration) {
  tokio::time::sleep(asked).await;
}

#[cfg(test)]
async fn sleep_for(asked: Duration) {
  WAITS.with(|waits| waits.borrow_mut().push(asked));
}

#[cfg(test)]
thread_local! {
  static WAITS: RefCell<Vec<Duration>> = const { RefCell::new(Vec::new()) };
}

/// The waits that this thread's reads recorded in place of sleeping.
#[cfg(test)]
pub fn recorded_waits() -> Vec<Duration> {
  WAITS.with(|waits| waits.borrow().clone())
}

fn wait_from(status: StatusCode, headers: &HeaderMap, now: u64) -> Option<Duration> {
  if !matches!(status, StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS) {
    return None;
  }
  if let Some(seconds) = number(headers, "retry-after") {
    return Some(Duration::from_secs(seconds.max(1)));
  }
  if headers.get(RATE_LIMIT_REMAINING_HEADER).and_then(|value| value.to_str().ok()) != Some("0") {
    return None;
  }
  let reset = number(headers, RATE_LIMIT_RESET_HEADER)?;
  Some(Duration::from_secs(reset.saturating_sub(now).max(1)))
}

fn number(headers: &HeaderMap, name: &str) -> Option<u64> {
  headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

fn now_epoch() -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is after the Unix epoch").as_secs()
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use http::{HeaderMap, HeaderValue, StatusCode};

  use super::wait_from;

  #[test]
  fn a_rate_limit_refusal_waits_for_what_github_asks_and_other_refusals_do_not() {
    let mut retry = HeaderMap::new();
    retry.insert("retry-after", HeaderValue::from_static("30"));
    assert_eq!(wait_from(StatusCode::FORBIDDEN, &retry, 0), Some(Duration::from_secs(30)));

    let mut reset = HeaderMap::new();
    reset.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
    reset.insert("x-ratelimit-reset", HeaderValue::from_static("1000"));
    assert_eq!(
      wait_from(StatusCode::TOO_MANY_REQUESTS, &reset, 990),
      Some(Duration::from_secs(10))
    );

    assert_eq!(wait_from(StatusCode::FORBIDDEN, &HeaderMap::new(), 0), None);
    assert_eq!(wait_from(StatusCode::NOT_FOUND, &retry, 0), None);
  }
}
