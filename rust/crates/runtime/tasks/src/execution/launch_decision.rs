//! The launch decision of a registered run: whether it settles with its recorded outcome, is withheld with a reason, or
//! launches. The decision reads the task state, its ancestry and the run's facts under the tree control lock. Each read
//! can fail. The caller lands such a failure on the run as its launch failure, so the run never waits without a fact.

use super::launch_types::LaunchSettlement;
use charliebot_core::event_types;
use charliebot_store::{Store, StoreResult};

/// What a registered run's launch decides before a process starts.
pub(super) enum LaunchDecision {
  /// The run has a terminal outcome already, which the launch returns.
  Settled(LaunchSettlement),
  /// The run is withheld for `reason`. `settle_closed` stops the run through the closed-task settlement.
  Withheld { reason: String, settle_closed: bool },
  /// Nothing withholds the run, so it launches.
  Launch,
}

/// Decide the launch of a registered run. The caller holds the tree control lock, so the task, its ancestry and the
/// run facts read here stay as they are read.
pub(super) fn decide_launch(
  store: &Store,
  session_id: &str,
  run_id: &str,
  worker_run: bool,
  disk_headroom: impl FnOnce() -> StoreResult<Option<String>>,
) -> StoreResult<LaunchDecision> {
  let facts = store.node_state(session_id)?;
  let state = facts.task_state()?;
  if state != "open" {
    return Ok(withhold(session_id, run_id, format!("task {session_id} is {state}"), true));
  }
  if let Some(reason) = store.closed_ancestor_blocker(session_id)? {
    return Ok(withhold(session_id, run_id, reason, true));
  }
  if let Some(outcome) = facts.runs.terminal_outcome(run_id)? {
    tracing::info!(target: "charliebot_tasks", session_id, run_id, "run_launch_refused_by_facts");
    let outcome = Some(outcome.as_str().to_string());
    return Ok(LaunchDecision::Settled(LaunchSettlement { outcome, withheld: None }));
  }
  if facts.runs.stop_requested(run_id, None) {
    return Ok(withhold(session_id, run_id, format!("run {run_id} has a durable stop request"), false));
  }
  if worker_run && let Some(reason) = disk_headroom()? {
    return Ok(withhold(session_id, run_id, reason, false));
  }
  Ok(LaunchDecision::Launch)
}

/// Withhold a run, logging the withhold under the event name its history carries.
fn withhold(session_id: &str, run_id: &str, reason: String, settle_closed: bool) -> LaunchDecision {
  tracing::info!(target: "charliebot_tasks", session_id, run_id, reason, "{}", event_types::RUN_LAUNCH_WITHHELD);
  LaunchDecision::Withheld { reason, settle_closed }
}
