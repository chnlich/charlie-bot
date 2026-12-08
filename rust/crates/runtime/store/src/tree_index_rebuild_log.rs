//! The log line of one task-tree index rebuild: how long its walk took, how many sessions the walk read, and how many
//! callers waited for the build while it ran. A walk that a stop request ends logs nothing.

use std::time::Instant;

use charliebot_core::logging::STORE_LOG_TARGET;

use crate::tree_index_flight_state::TreeIndexFlight;

/// The start of one rebuild's walk, with the number of callers that had waited on the flight by then.
pub(crate) struct RebuildTimer {
  started: Instant,
  waited_before: u64,
}

impl RebuildTimer {
  pub(crate) fn start(flight: &TreeIndexFlight) -> Self {
    Self { started: Instant::now(), waited_before: flight.callers_waited() }
  }

  /// Logs the finished walk over `sessions` sessions, with the callers that waited on the flight during it.
  pub(crate) fn finish(self, flight: &TreeIndexFlight, sessions: usize) {
    let waiters = flight.callers_waited() - self.waited_before;
    let duration_ms = self.started.elapsed().as_millis() as u64;
    tracing::info!(target: STORE_LOG_TARGET, sessions, duration_ms, waiters, "task_tree_index_rebuilt");
  }
}
