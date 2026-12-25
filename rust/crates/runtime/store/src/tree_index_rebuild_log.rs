//! The log line of one task-tree index rebuild: what invalidated the index, how long its walk took, how much of that each kind
//! of path query took, how long the walking thread was off the CPU, how many sessions the walk
//! read, and how many callers waited for the build while it ran. A walk that a stop request ends
//! logs nothing.

use std::time::{Duration, Instant};

use charliebot_core::logging::STORE_LOG_TARGET;
use nix::time::{ClockId, clock_gettime};

use crate::tree_index_flight_state::TreeIndexFlight;

/// The wall time of one walk's path queries, by kind.
#[derive(Default)]
pub(crate) struct WalkTimes {
  /// Listing the sessions directory.
  pub(crate) list: Duration,
  /// The stat of each session's metadata file and live log.
  pub(crate) inputs: Duration,
  /// The metadata cache's stat of each entry, and the metadata files it did not hold.
  pub(crate) metadata: Duration,
  /// Wall time for parallel state reads, including any log tails missing from recovery.
  pub(crate) task_state: Duration,
  /// Archive inheritance and structural lines computed from the states in memory.
  pub(crate) archived: Duration,
}

/// The start of one rebuild's walk, with the number of callers that had waited on the flight by then.
pub(crate) struct RebuildTimer {
  started: Instant,
  cpu_at_start: Duration,
  waited_before: u64,
}

/// The CPU time the calling thread has used.
fn thread_cpu_time() -> Duration {
  clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID).expect("Linux has a thread CPU clock").into()
}

impl RebuildTimer {
  pub(crate) fn start(flight: &TreeIndexFlight) -> Self {
    Self {
      started: Instant::now(),
      cpu_at_start: thread_cpu_time(),
      waited_before: flight.callers_waited(),
    }
  }

  /// Logs the finished walk over `sessions` sessions, with the callers that waited on the flight
  /// during it. It runs on the thread that started the timer, so `thread_wait_ms` is the walk's
  /// leader time off the CPU, including time spent waiting for the parallel reads.
  pub(crate) fn finish(
    self,
    flight: &TreeIndexFlight,
    cause: &'static str,
    sessions: usize,
    times: &WalkTimes,
  ) {
    let waiters = flight.callers_waited() - self.waited_before;
    let elapsed = self.started.elapsed();
    let thread_wait = elapsed.saturating_sub(thread_cpu_time() - self.cpu_at_start);
    let millis = |time: Duration| time.as_millis() as u64;
    tracing::info!(
      target: STORE_LOG_TARGET,
      cause,
      sessions,
      duration_ms = millis(elapsed),
      list_ms = millis(times.list),
      inputs_ms = millis(times.inputs),
      metadata_ms = millis(times.metadata),
      task_state_ms = millis(times.task_state),
      archived_ms = millis(times.archived),
      thread_wait_ms = millis(thread_wait),
      waiters,
      "task_tree_index_rebuilt"
    );
  }
}
