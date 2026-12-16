//! The launch decision of a registered run: whether it settles with its recorded outcome, is withheld with a reason, or
//! launches. The decision reads the task state, its ancestry and the run's facts under the tree control lock. Each read
//! can fail. The caller lands such a failure on the run as its launch failure, so the run never waits without a fact.

use super::launch_types::LaunchSettlement;
use super::model::closed_task_stop_request_id;
use crate::dispatch::launch_withheld_stop_request_id;
use charliebot_core::event_types;
use charliebot_store::{Store, StoreResult};

/// What a registered run's launch decides before a process starts.
pub(super) enum LaunchDecision {
  /// The run has a terminal outcome already, which the launch returns.
  Settled(LaunchSettlement),
  /// The run is withheld for `reason`. `stop_request` stops the run durably under that request id, so it never
  /// launches again; `None` leaves it queued.
  Withheld { reason: String, stop_request: Option<String> },
  /// The run waits in the queue for disk headroom, which `reason` names. It has no stop request and no fact; the
  /// held-run pass starts it once the headroom check passes.
  Held { reason: String },
  /// Nothing withholds the run, so it launches.
  Launch,
}

/// Decide the launch of a registered run. The caller holds the tree control lock, so the task, its ancestry and the
/// run facts read here stay as they are read. `held_on_low_disk` says whether the queue owns the run: a queued run
/// that the disk check refuses is held, while a run that a sequence launches and awaits is withheld with a stop.
pub(super) fn decide_launch(
  store: &Store,
  session_id: &str,
  run_id: &str,
  worker_run: bool,
  held_on_low_disk: bool,
  disk_headroom: impl FnOnce() -> StoreResult<Option<String>>,
) -> StoreResult<LaunchDecision> {
  let facts = store.node_state(session_id)?;
  let state = facts.task_state()?;
  if state != "open" {
    let stop_request = closed_task_stop_request_id(run_id);
    return Ok(withhold(session_id, run_id, format!("task {session_id} is {state}"), Some(stop_request)));
  }
  if let Some(reason) = store.closed_ancestor_blocker(session_id)? {
    let stop_request = closed_task_stop_request_id(run_id);
    return Ok(withhold(session_id, run_id, reason, Some(stop_request)));
  }
  if let Some(outcome) = facts.runs.terminal_outcome(run_id)? {
    tracing::info!(target: "charliebot_tasks", session_id, run_id, "run_launch_refused_by_facts");
    let outcome = Some(outcome.as_str().to_string());
    return Ok(LaunchDecision::Settled(LaunchSettlement { outcome, withheld: None }));
  }
  if facts.runs.stop_requested(run_id, None) {
    return Ok(withhold(session_id, run_id, format!("run {run_id} has a durable stop request"), None));
  }
  if worker_run && let Some(reason) = disk_headroom()? {
    if held_on_low_disk {
      tracing::info!(target: "charliebot_tasks", session_id, run_id, reason, "run_launch_held");
      return Ok(LaunchDecision::Held { reason });
    }
    let stop_request = launch_withheld_stop_request_id(run_id);
    return Ok(withhold(session_id, run_id, reason, Some(stop_request)));
  }
  Ok(LaunchDecision::Launch)
}

/// Withhold a run, logging the withhold under the event name its history carries.
fn withhold(session_id: &str, run_id: &str, reason: String, stop_request: Option<String>) -> LaunchDecision {
  tracing::info!(target: "charliebot_tasks", session_id, run_id, reason, "{}", event_types::RUN_LAUNCH_WITHHELD);
  LaunchDecision::Withheld { reason, stop_request }
}
