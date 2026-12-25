//! The phase times of one status read. A read that takes [`SLOW_READ`] or more writes one `web_status_read_phases` log
//! line when its timer drops, so a caller that disconnects mid-read still leaves the phases that ended.

use std::time::{Duration, Instant};

const SLOW_READ: Duration = Duration::from_secs(1);

/// The laps of one read, in order. Each lap is the milliseconds since the previous lap.
pub(crate) struct ReadTiming {
  session_id: String,
  started: Instant,
  last: Instant,
  laps: Vec<(&'static str, u128)>,
}

impl ReadTiming {
  pub(crate) fn start(session_id: &str) -> Self {
    let now = Instant::now();
    Self { session_id: session_id.to_string(), started: now, last: now, laps: Vec::new() }
  }

  /// Records the time since the previous lap under `name`.
  pub(crate) fn lap(&mut self, name: &'static str) {
    self.lap_at(name, Instant::now());
  }

  /// Records the time from the previous lap to `now` under `name`, for a lap that ended inside blocking work.
  pub(crate) fn lap_at(&mut self, name: &'static str, now: Instant) {
    self.laps.push((name, now.duration_since(self.last).as_millis()));
    self.last = now;
  }
}

impl Drop for ReadTiming {
  fn drop(&mut self) {
    let total = self.started.elapsed();
    if total < SLOW_READ {
      return;
    }
    let laps =
      self.laps.iter().map(|(name, ms)| format!("{name}={ms}")).collect::<Vec<_>>().join(" ");
    tracing::info!(
      session = %self.session_id,
      total_ms = total.as_millis() as u64,
      laps,
      "web_status_read_phases"
    );
  }
}
