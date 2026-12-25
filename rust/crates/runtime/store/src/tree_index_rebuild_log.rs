//! The log line of one task-tree index rebuild: what invalidated the index, how long its walk took, how much of that
//! each kind of path query took, where the state-reading threads' time went, how long the host stalled on CPU, disk and memory
//! meanwhile, how many sessions the walk read, and how many callers waited for the build while it ran. A walk that a stop request ends
//! logs nothing.

use std::time::{Duration, Instant};

use charliebot_core::host_pressure::HostStall;
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::thread_usage::ThreadUsage;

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
  /// What each state-reading thread spent. `task_state` is their wall time; these say on what.
  pub(crate) state_threads: Vec<ThreadUsage>,
}

/// The start of one rebuild's walk, with the number of callers that had waited on the flight by then.
pub(crate) struct RebuildTimer {
  started: Instant,
  stall_at_start: HostStall,
  waited_before: u64,
}

impl RebuildTimer {
  pub(crate) fn start(flight: &TreeIndexFlight) -> Self {
    Self {
      started: Instant::now(),
      stall_at_start: HostStall::now(),
      waited_before: flight.callers_waited(),
    }
  }

  /// Logs the finished walk over `sessions` sessions, with the callers that waited on the flight
  /// during it. The `state_` fields are sums over the reading threads, so they compare with
  /// `task_state_ms` times `state_threads`. A `state_blocked_ms` that dominates with little disk read and no major
  /// fault is lock waiting.
  pub(crate) fn finish(
    self,
    flight: &TreeIndexFlight,
    cause: &'static str,
    sessions: usize,
    times: &WalkTimes,
  ) {
    let waiters = flight.callers_waited() - self.waited_before;
    let elapsed = self.started.elapsed();
    let stall = HostStall::now().since(&self.stall_at_start);
    let mut state = ThreadUsage::default();
    for &thread in &times.state_threads {
      state += thread;
    }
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
      state_threads = times.state_threads.len(),
      state_cpu_ms = millis(state.cpu),
      state_run_queue_ms = millis(state.run_queue),
      state_blocked_ms = millis(state.blocked()),
      state_disk_read_kb = state.disk_read_bytes / 1024,
      state_major_faults = state.major_faults,
      host_cpu_stall_ms = stall.cpu.map(millis),
      host_io_stall_ms = stall.io.map(millis),
      host_memory_stall_ms = stall.memory.map(millis),
      waiters,
      "task_tree_index_rebuilt"
    );
  }
}
