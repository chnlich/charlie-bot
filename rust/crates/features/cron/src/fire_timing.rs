//! The timing of a scheduler tick, and the delay of each fire the tick decides.
//!
//! Regular ticks run on a grid of minutes: a tick wakes `WAKE_OFFSET_SECS` after each minute, and the next tick wakes one
//! period after the last wake target. A tick that overruns its period skips the wake target it missed. A fire's delay
//! is the time from its due time to the moment its outcome is written. That time has five stretches, and each one has a
//! cause the server log names:
//!
//! - `hold`: a retry waits for the time the quota error named, or the next minute (`held_until`);
//! - `boot`: the due time came before the scheduler started, so the fire is a catch-up after boot;
//! - `cadence`: the due time came before the tick's wake target;
//! - `runtime lag`: the tick woke after its wake target;
//! - `host gate` and `tick work`: after the wake, the host checks the fire waited on, and the other work before its
//!   outcome: the tick's binding pass and the fire's own checks. A task's due fire is decided in that task's own tick
//!   work, so another task's slow work does not appear here.

use std::time::Instant;

use anyhow::Context;
use chrono::{DateTime, Duration, Utc};

/// The length of a tick period, in seconds. The ticks wake on the minute grid.
pub(crate) const TICK_SECONDS: i64 = 60;
/// How long after each minute a tick wakes, so the minute's due fires are at or before the wake.
const WAKE_OFFSET_SECS: i64 = 1;
/// A fire that reaches its session more than this many seconds after its due time carries a sentence with its delay and
/// cause.
pub(crate) const LATE_AFTER_SECS: i64 = 60;

/// The timing of one tick: the moment it was due to wake, the moment it woke, and the host-check time it has waited on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TickTiming {
  wake_target: DateTime<Utc>,
  woke_at: DateTime<Utc>,
  woke_instant: Instant,
  started_at: Option<DateTime<Utc>>,
  host_gate: Duration,
}

impl TickTiming {
  /// The timing of a tick that woke at `woke_at`, due to wake at `wake_target`. `started_at` is the scheduler's start,
  /// when a loop runs; a tick run without a loop has none.
  pub(crate) fn new(
    wake_target: DateTime<Utc>,
    woke_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
  ) -> Self {
    Self {
      wake_target,
      woke_at,
      woke_instant: Instant::now(),
      started_at,
      host_gate: Duration::zero(),
    }
  }

  /// The timing of a tick that wakes now, on time, and has no scheduler start.
  pub(crate) fn at(now: DateTime<Utc>) -> Self {
    Self::new(now, now, None)
  }

  /// The timing of the loop's tick that wakes now for `wake_target`.
  pub(crate) fn woken(wake_target: DateTime<Utc>, started_at: DateTime<Utc>) -> Self {
    Self::new(wake_target, Utc::now(), Some(started_at))
  }

  /// The tick's clock: the moment it woke.
  pub(crate) fn woke_at(&self) -> DateTime<Utc> {
    self.woke_at
  }

  /// The extra wake between regular ticks checks only midpoints.
  pub(crate) fn midpoint_only(&self) -> bool {
    self.wake_target.timestamp().rem_euclid(TICK_SECONDS) == TICK_SECONDS / 2 + WAKE_OFFSET_SECS
      && self.started_at.is_some()
  }

  /// Whether this tick is the first to see `moment`: it lies after the wake target one period back, and not before the
  /// scheduler's start.
  pub(crate) fn reaches(&self, moment: DateTime<Utc>) -> bool {
    moment > self.wake_target - Duration::seconds(TICK_SECONDS / 2)
      && moment <= self.woke_at
      && self.started_at.is_none_or(|started| moment >= started)
  }

  /// Adds the time a host check held the tick.
  pub(crate) fn add_host_gate(&mut self, elapsed: std::time::Duration) {
    self.host_gate +=
      Duration::from_std(elapsed).expect("a host check's wait fits the clock's range");
  }

  /// The moment this decision is written: the tick's clock plus the time since the tick woke. The host checks run
  /// inside the tick, so the time since the wake is at least their total.
  fn written_at(&self) -> DateTime<Utc> {
    let elapsed =
      Duration::from_std(self.woke_instant.elapsed()).expect("a tick's run fits the clock's range");
    self.woke_at + elapsed.max(self.host_gate)
  }
}

/// The wake target of the tick after `previous`: one period after it, or the first wake after `now` when the previous
/// tick overran that target. A clock that stepped back by more than a period puts that target further than a period
/// away, so the tick waits for the grid instead. The first tick has no `previous`.
pub(crate) fn next_wake(previous: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
  if let Some(previous) = previous {
    let next = previous + Duration::seconds(TICK_SECONDS);
    if next >= now && next - now <= Duration::seconds(TICK_SECONDS) {
      return next;
    }
  }
  let secs = now.timestamp();
  let minute = secs - secs.rem_euclid(TICK_SECONDS) + TICK_SECONDS;
  DateTime::from_timestamp(minute + WAKE_OFFSET_SECS, 0)
    .expect("a minute of the current clock fits the clock's range")
}

/// A midpoint between consecutive cron minutes falls before the next regular tick.
pub(crate) fn midpoint_wake(regular: DateTime<Utc>) -> DateTime<Utc> {
  regular - Duration::seconds(TICK_SECONDS / 2)
}

/// Sleeps until `target`. A target already past returns at once.
pub(crate) async fn sleep_until(target: DateTime<Utc>) {
  let wait = (target - Utc::now()).to_std().unwrap_or_default();
  tokio::time::sleep(wait).await;
}

/// The delay of one due fire, split by cause, in milliseconds. `cause` names the largest share, or `none` when the
/// fire had no delay.
#[derive(Debug, PartialEq)]
pub(crate) struct FireDelay {
  pub(crate) delay_ms: i64,
  pub(crate) cause: &'static str,
  pub(crate) cause_ms: i64,
  pub(crate) hold_ms: i64,
  pub(crate) boot_ms: i64,
  pub(crate) cadence_ms: i64,
  pub(crate) runtime_lag_ms: i64,
  pub(crate) host_gate_ms: i64,
  pub(crate) tick_work_ms: i64,
}

impl FireDelay {
  /// The delay of a fire due at `due`, decided now by the tick `timing` describes. `held_until` is the moment a retry
  /// may resume, and `None` for a fire that was due.
  pub(crate) fn decided(
    due: DateTime<Utc>,
    held_until: Option<DateTime<Utc>>,
    timing: &TickTiming,
  ) -> Self {
    let hold_end = held_until.map_or(due, |resume| resume.max(due));
    let boot_end = timing.started_at.map_or(hold_end, |started| started.max(hold_end));
    let cadence_end = timing.wake_target.max(boot_end);
    let woke = timing.woke_at.max(cadence_end);
    let written = timing.written_at().max(woke);
    let after_wake = written - woke;
    let host_gate = timing.host_gate.min(after_wake);
    let parts = [
      ("a retry held by a quota error", hold_end - due),
      ("catch-up after boot", boot_end - hold_end),
      ("tick cadence", cadence_end - boot_end),
      ("runtime lag", woke - cadence_end),
      ("host gate", host_gate),
      ("tick work", after_wake - host_gate),
    ];
    let mut cause = ("none", Duration::zero());
    for (name, share) in parts {
      if share > cause.1 {
        cause = (name, share);
      }
    }
    Self {
      delay_ms: (written - due).num_milliseconds(),
      cause: cause.0,
      cause_ms: cause.1.num_milliseconds(),
      hold_ms: parts[0].1.num_milliseconds(),
      boot_ms: parts[1].1.num_milliseconds(),
      cadence_ms: parts[2].1.num_milliseconds(),
      runtime_lag_ms: parts[3].1.num_milliseconds(),
      host_gate_ms: parts[4].1.num_milliseconds(),
      tick_work_ms: parts[5].1.num_milliseconds(),
    }
  }

  /// The sentence the session receives with a fire delivered more than `LATE_AFTER_SECS` after its due time, or `None`.
  pub(crate) fn late_sentence(&self) -> Option<String> {
    if self.delay_ms <= LATE_AFTER_SECS * 1000 {
      return None;
    }
    Some(format!(
      "This fire was delivered {} s after its due time; its largest cause was {} ({} s).",
      self.delay_ms / 1000,
      self.cause,
      self.cause_ms / 1000
    ))
  }
}

/// The message with a late fire's sentence after it, or the message as it is when the fire was on time.
pub(crate) fn with_sentence(message: String, sentence: Option<&str>) -> String {
  match sentence {
    None => message,
    Some(sentence) if message.is_empty() => sentence.to_string(),
    Some(sentence) => format!("{message}\n\n{sentence}"),
  }
}

/// The instant of a due time or a hold's end, written as an RFC 3339 text.
pub(crate) fn parse_instant(text: &str) -> anyhow::Result<DateTime<Utc>> {
  let instant = DateTime::parse_from_rfc3339(text)
    .with_context(|| format!("{text} is not an RFC 3339 time"))?;
  Ok(instant.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
  use chrono::TimeZone;

  use super::*;

  /// The 14:MM:SS UTC moment of the test day.
  fn at(minute: u32, second: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 14, minute, second).unwrap()
  }

  #[test]
  fn the_first_wake_is_one_offset_after_the_next_minute_and_a_period_follows_it() {
    assert_eq!(next_wake(None, at(7, 20)), at(8, 1));
    assert_eq!(next_wake(Some(at(7, 1)), at(7, 2)), at(8, 1));
  }

  #[test]
  fn a_tick_that_overran_its_wake_target_waits_for_the_next_grid_wake() {
    assert_eq!(next_wake(Some(at(7, 1)), at(8, 30)), at(9, 1));
  }

  #[test]
  fn a_clock_that_stepped_back_past_a_period_waits_for_the_grid_not_the_old_target() {
    // The target one period after 14:09:01 is 14:10:01, three minutes past the stepped clock: the tick wakes on the grid.
    assert_eq!(next_wake(Some(at(9, 1)), at(7, 0)), at(8, 1));
  }

  #[test]
  fn a_fire_decided_on_its_wake_is_not_late() {
    let timing = TickTiming::at(at(7, 0));
    let delay = FireDelay::decided(at(7, 0), None, &timing);
    assert!(delay.late_sentence().is_none());
    assert_eq!(delay.runtime_lag_ms, 0);
  }

  #[test]
  fn a_wake_that_ran_late_is_named_as_runtime_lag() {
    let timing = TickTiming::new(at(7, 1), at(7, 16), None);
    let delay = FireDelay::decided(at(7, 0), None, &timing);
    assert_eq!(delay.cause, "runtime lag");
    assert_eq!(delay.runtime_lag_ms, 15_000);
    assert!(delay.late_sentence().is_none(), "a fifteen-second delay is within a minute");
  }

  #[test]
  fn a_delivery_over_a_minute_late_gives_its_delay_and_cause_in_one_sentence() {
    let timing = TickTiming::new(at(7, 1), at(8, 16), None);
    let delay = FireDelay::decided(at(7, 0), None, &timing);
    assert_eq!(delay.cause, "runtime lag");
    assert_eq!(delay.runtime_lag_ms, 75_000);
    assert_eq!(
      delay.late_sentence().as_deref(),
      Some(
        "This fire was delivered 76 s after its due time; its largest cause was runtime lag (75 s)."
      )
    );
  }

  #[test]
  fn a_due_fire_that_came_before_the_scheduler_started_is_named_catch_up_after_boot() {
    let timing = TickTiming::new(at(7, 1), at(7, 1), Some(at(7, 50)));
    let delay = FireDelay::decided(at(7, 0), None, &timing);
    assert_eq!(delay.cause, "catch-up after boot");
    assert_eq!(delay.boot_ms, 50_000);
    assert_eq!(delay.cadence_ms, 0);
  }

  #[test]
  fn a_retry_is_named_by_its_hold_before_the_wake_that_admitted_it() {
    let timing = TickTiming::new(at(7, 1), at(7, 1), None);
    let delay = FireDelay::decided(at(7, 0), Some(at(7, 30)), &timing);
    assert_eq!(delay.cause, "a retry held by a quota error");
    assert_eq!(delay.hold_ms, 30_000);
  }

  #[test]
  fn a_host_check_on_the_tick_is_its_host_gate_share_after_the_wake() {
    let mut timing = TickTiming::new(at(7, 1), at(7, 1), None);
    timing.add_host_gate(std::time::Duration::from_secs(90));
    let delay = FireDelay::decided(at(7, 0), None, &timing);
    assert_eq!(delay.cause, "host gate");
    assert_eq!(delay.host_gate_ms, 90_000);
    assert_eq!(delay.delay_ms, delay.cadence_ms + delay.host_gate_ms + delay.tick_work_ms);
  }
}
