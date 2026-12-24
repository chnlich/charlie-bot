//! The run deadline: the time a disk-sweep run may take from its start, read through an injected clock.
//!
//! The handler starts the budget before its scan. A run checks it at each path boundary; once it has passed, the run
//! stops there, and the paths it has not reached are recorded as not run.

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// The monotonic clock a deadline reads. The handler passes the system clock; a test passes its own.
pub trait Clock: Send + Sync {
  fn now(&self) -> Instant;
}

/// The clock of the running process.
#[derive(Debug)]
pub struct SystemClock;

impl Clock for SystemClock {
  fn now(&self) -> Instant {
    Instant::now()
  }
}

/// A run's budget, started when the run started. The limit is the configured `run_deadline_seconds`. It is `None` only
/// when no standing class is configured, and then a run reaches no path boundary at which to check it.
#[derive(Clone)]
pub struct Deadline {
  clock: Arc<dyn Clock>,
  started: Instant,
  limit: Option<Duration>,
}

impl Deadline {
  /// Starts the budget now, on `clock`.
  pub fn start(clock: Arc<dyn Clock>, limit_seconds: Option<u64>) -> Self {
    let started = clock.now();
    Self::start_at(clock, started, limit_seconds)
  }

  /// Starts the budget at the supplied instant, on the supplied clock.
  pub fn start_at(clock: Arc<dyn Clock>, started: Instant, limit_seconds: Option<u64>) -> Self {
    Self { clock, started, limit: limit_seconds.map(Duration::from_secs) }
  }

  /// Whether the budget has run out at the clock's current time.
  pub fn expired(&self) -> bool {
    self.limit.is_some_and(|limit| self.clock.now().duration_since(self.started) >= limit)
  }

  /// The reason a stopped run reports: the limit it passed.
  pub fn stop_reason(&self) -> String {
    let seconds = self.limit.expect("only a deadline with a limit expires").as_secs();
    format!("run deadline of {seconds} s exceeded")
  }
}

/// A clock that moves forward by `step` on every read, so a test reaches its deadline at a chosen read.
#[cfg(test)]
pub(crate) struct StepClock {
  start: Instant,
  step: Duration,
  reads: AtomicU32,
}

#[cfg(test)]
impl StepClock {
  pub(crate) fn new(step: Duration) -> Arc<Self> {
    Arc::new(Self { start: Instant::now(), step, reads: AtomicU32::new(0) })
  }
}

#[cfg(test)]
impl Clock for StepClock {
  fn now(&self) -> Instant {
    let reads = self.reads.fetch_add(1, Ordering::SeqCst);
    self.start + self.step * reads
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::{Clock, Deadline, StepClock};

  #[test]
  fn start_at_counts_time_before_the_deadline_was_constructed() {
    let clock = StepClock::new(Duration::from_secs(1));
    let started = clock.now();
    let deadline = Deadline::start_at(clock, started, Some(2));

    assert!(!deadline.expired());
    assert!(deadline.expired());
  }
}
