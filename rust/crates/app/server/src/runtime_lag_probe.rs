//! The runtime-lag probe: one task that asks to wake every second and logs `runtime_lag` when a wake comes more than
//! two seconds after its due time.
//!
//! A late wake means the runtime ran no timer for that long, for example because every worker was blocked; it is
//! logged when the block ends, with how late it was. One blocked worker alone does not stop the timers
//! (`driver_handover`). The switch `ENABLE_RUNTIME_LAG_PROBE` turns the probe off; it is on by default.

use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use charliebot_core::env_switch;

/// The switch. Unset, `1` and `true` leave the probe on; `0` and `false` (any case) turn it off.
pub const ENABLE_RUNTIME_LAG_PROBE: &str = "ENABLE_RUNTIME_LAG_PROBE";

/// The gap between two wake requests.
const TICK: Duration = Duration::from_secs(1);
/// The lateness from which a wake is logged.
const LATE_AFTER: Duration = Duration::from_secs(2);

/// Reads the switch from the environment. An unparseable value is an error that stops startup.
pub fn enabled_from_env() -> Result<bool, String> {
  env_switch::enabled_from_env(ENABLE_RUNTIME_LAG_PROBE)
}

/// Starts the probe when `enabled`, and returns `None` when it is off.
pub fn start(enabled: bool) -> Option<JoinHandle<()>> {
  enabled.then(|| tokio::spawn(probe(TICK, LATE_AFTER)))
}

/// Asks for a wake `tick` after each one, and logs each wake that comes more than `late_after` after its due time.
async fn probe(tick: Duration, late_after: Duration) {
  loop {
    let asked = Instant::now();
    tokio::time::sleep(tick).await;
    let late = asked.elapsed().saturating_sub(tick);
    if late > late_after {
      tracing::warn!(late_ms = late.as_millis() as u64, "runtime_lag");
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::test_support::{RecordedEvents, install_events};

  use super::*;

  /// The `late_ms` values of the logged `runtime_lag` events, in order.
  fn late_values(recorded: &RecordedEvents) -> Vec<u64> {
    recorded
      .events()
      .iter()
      .filter_map(|event| event.get("late_ms"))
      .map(|value| {
        value
          .parse::<u64>()
          .unwrap_or_else(|error| panic!("late_ms is numeric, got {value}: {error}"))
      })
      .collect()
  }

  #[test]
  fn a_switch_turned_off_starts_no_probe() {
    assert!(start(false).is_none());
  }

  #[tokio::test]
  async fn a_wake_that_comes_late_is_logged_with_its_lateness() {
    let recorded = RecordedEvents::default();
    let _capture = install_events(Arc::new(recorded.clone()));
    let probe_task = tokio::spawn(probe(Duration::from_millis(5), Duration::from_millis(15)));
    // The probe runs once, and its wake is due 5 ms after that.
    tokio::task::yield_now().await;
    // Block the runtime's only thread past the probe's due time.
    std::thread::sleep(Duration::from_millis(40));

    let deadline = Instant::now() + Duration::from_secs(1);
    while late_values(&recorded).is_empty() {
      assert!(Instant::now() < deadline, "the late wake is logged");
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
    probe_task.abort();

    let late = late_values(&recorded);
    assert!(late[0] >= 15, "the line reports the wake's lateness past the limit, got {late:?}");
  }

  #[tokio::test]
  async fn a_wake_on_time_logs_nothing() {
    let recorded = RecordedEvents::default();
    let _capture = install_events(Arc::new(recorded.clone()));
    let probe_task = tokio::spawn(probe(Duration::from_millis(5), Duration::from_millis(500)));
    tokio::time::sleep(Duration::from_millis(20)).await;
    probe_task.abort();
    assert!(late_values(&recorded).is_empty());
  }
}
