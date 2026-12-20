//! The step timings of one pending-wake check. A check times each step it runs. A check that takes at least
//! `SLOW_CHECK` logs one `pending_wake_slow` line for the whole check and one `pending_wake_step` line per step
//! it ran. A faster check logs nothing, so the timings cost no line on the fast path.

use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The check's total time from which its steps are logged.
pub(crate) const SLOW_CHECK: Duration = Duration::from_secs(5);

/// The steps of one check in the order they completed, each with the name of its step and its duration.
#[derive(Default)]
pub(crate) struct StepTimes {
  steps: Mutex<Vec<(&'static str, Duration)>>,
}

impl StepTimes {
  /// Runs `step` and records its duration under `name`, whatever it returns.
  pub(crate) fn timed<T>(&self, name: &'static str, step: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let value = step();
    self.record_since(name, started);
    value
  }

  /// Awaits `step` and records its duration under `name`, whatever it returns.
  pub(crate) async fn timed_async<T>(
    &self,
    name: &'static str,
    step: impl Future<Output = T>,
  ) -> T {
    let started = Instant::now();
    let value = step.await;
    self.record_since(name, started);
    value
  }

  /// Records the time since `started` under `name`.
  pub(crate) fn record_since(&self, name: &'static str, started: Instant) {
    let elapsed = started.elapsed();
    self.steps.lock().expect("the step timings are not poisoned").push((name, elapsed));
  }

  /// Logs the check's total and each recorded step when the total reaches `threshold`.
  pub(crate) fn log_if_slow(&self, session_id: &str, total: Duration, threshold: Duration) {
    if total < threshold {
      return;
    }
    let steps = self.steps.lock().expect("the step timings are not poisoned");
    let total_ms = total.as_millis() as u64;
    tracing::warn!(session = session_id, total_ms, steps = steps.len(), "pending_wake_slow");
    for (step, elapsed) in steps.iter() {
      tracing::warn!(
        session = session_id,
        step,
        ms = elapsed.as_millis() as u64,
        "pending_wake_step"
      );
    }
  }
}
