//! The launch decision of a registered run: whether it settles with its recorded outcome, is withheld with a reason,
//! is held for disk headroom, or launches. The decision reads the task state, its ancestry and the run's facts under the
//! tree control lock. Each read can fail. The caller lands such a failure on the run as its launch failure, so the run
//! never waits without a fact.

use super::launch_types::LaunchSettlement;
use super::model::{TaskExecutionAdapter, closed_task_stop_request_id};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_services::sequence::EndedRunStop;
use charliebot_store::{RunRecord, Store, StoreError, StoreResult};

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
/// run facts read here stay as they are read. A worker run that the disk check refuses is held, whatever sequence or
/// queue owns it. A run whose sequence has ended is withheld before the disk check, so the check cannot hold it.
pub(super) fn decide_launch(
  store: &Store,
  session_id: &str,
  run_id: &str,
  worker_run: bool,
  ended_stop: impl FnOnce() -> StoreResult<Option<EndedRunStop>>,
  disk_headroom: impl FnOnce() -> StoreResult<Option<String>>,
) -> StoreResult<LaunchDecision> {
  let facts = store.node_state(session_id)?;
  let state = facts.task_state()?;
  if state != "open" {
    let stop_request = closed_task_stop_request_id(run_id);
    return Ok(withhold(
      session_id,
      run_id,
      format!("task {session_id} is {state}"),
      Some(stop_request),
    ));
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
    return Ok(withhold(
      session_id,
      run_id,
      format!("run {run_id} has a durable stop request"),
      None,
    ));
  }
  if let Some(ended) = ended_stop()? {
    return Ok(withhold(session_id, run_id, ended.reason, Some(ended.stop_request)));
  }
  if worker_run && let Some(reason) = disk_headroom()? {
    tracing::info!(target: "charliebot_tasks", session_id, run_id, reason, "run_launch_held");
    return Ok(LaunchDecision::Held { reason });
  }
  Ok(LaunchDecision::Launch)
}

/// Withhold a run, logging the withhold under the event name its history carries.
fn withhold(
  session_id: &str,
  run_id: &str,
  reason: String,
  stop_request: Option<String>,
) -> LaunchDecision {
  tracing::info!(target: "charliebot_tasks", session_id, run_id, reason, "{}", event_types::RUN_LAUNCH_WITHHELD);
  LaunchDecision::Withheld { reason, stop_request }
}

impl TaskExecutionAdapter {
  /// The stop that the run's sequence sets on it because the sequence ended, read at each launch decision. A run with no
  /// sequence has none. A sequence kind that no controller owns has none either: its launch fails in its turn with the
  /// controller error, after the disk check, as it did before the decision read sequences.
  pub(super) fn ended_sequence_stop(
    &self,
    cfg: &CharlieBotConfig,
    run: &RunRecord,
  ) -> StoreResult<Option<EndedRunStop>> {
    let Some(sequence) = run.sequence_ref.as_ref() else {
      return Ok(None);
    };
    let Some(controller) = self.owning_controller(&sequence.kind) else {
      return Ok(None);
    };
    controller.ended_run_stop(cfg, run).map_err(|error| StoreError::new(format!("{error:#}")))
  }
}
