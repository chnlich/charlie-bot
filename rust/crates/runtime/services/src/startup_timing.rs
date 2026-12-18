//! The startup segments of one server start, from process start to `server_ready`.
//!
//! A segment is one stretch of the startup path, such as the store open, one pre-recovery step or
//! one service start. [`StartupClock::segment`] ends the open segment and logs `startup_segment
//! segment=<name> elapsed_ms=<ms> at_ms=<ms>`. The next segment starts at that instant, so the
//! segments leave no gap between them.
//!
//! `at_ms` is the segment's end, in milliseconds since the clock started, rounded half to even.
//! `elapsed_ms` is the difference between two consecutive `at_ms` values, so the `elapsed_ms`
//! values of one start sum to its last `at_ms`. The server logs that last `at_ms` as `ready_in_ms`
//! on `server_ready`.
//!
//! The recovery steps run as tasks while the early services start. A `recovery:<step>` segment is
//! therefore the time the startup path waits for that step after the services before it have
//! started. The step's own log line, such as `task_tree_recovery_done elapsed_ms`, gives its full
//! run time.

use std::time::Instant;

use charliebot_core::event_types;
use charliebot_core::timefmt::duration_millis;

/// The clock of one server start. The server starts it where `ready_in_ms` begins and passes it
/// down the startup path.
pub struct StartupClock {
  started: Instant,
  last_at_ms: u64,
}

impl StartupClock {
  /// A clock whose segments count from `started`.
  pub fn new(started: Instant) -> Self {
    Self { started, last_at_ms: 0 }
  }

  /// Ends the open segment as `name`, logs it, and returns its `at_ms`.
  pub fn segment(&mut self, name: &str) -> u64 {
    let at_ms = duration_millis(self.started.elapsed());
    let elapsed_ms = at_ms - self.last_at_ms;
    self.last_at_ms = at_ms;
    tracing::info!(segment = name, elapsed_ms, at_ms, "{}", event_types::STARTUP_SEGMENT_EVENT);
    at_ms
  }
}

/// The time from which a boot step logs its own `boot_step_slow` line.
const SLOW_BOOT_STEP_MS: u128 = 1000;

/// Logs `boot_step_slow step=<name> elapsed_ms=<ms>` when it drops after [`SLOW_BOOT_STEP_MS`] or
/// more. A step that runs in parts holds one guard across all of them, so the line gives the whole
/// step, and the segments of the startup path do not hide it.
pub struct SlowBootStep {
  name: &'static str,
  started: Instant,
}

impl SlowBootStep {
  /// The guard of the step `name`, which starts now.
  pub fn start(name: &'static str) -> Self {
    Self { name, started: Instant::now() }
  }
}

impl Drop for SlowBootStep {
  fn drop(&mut self) {
    let elapsed_ms = self.started.elapsed().as_millis();
    if elapsed_ms >= SLOW_BOOT_STEP_MS {
      tracing::info!(step = self.name, elapsed_ms = elapsed_ms as u64, "boot_step_slow");
    }
  }
}
