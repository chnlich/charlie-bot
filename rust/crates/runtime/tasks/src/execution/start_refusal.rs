//! A launch whose agent start the server's stop refused.
//!
//! The refusal keeps the run queued. When the refusal came after the run's process identity was recorded, the identity
//! is cleared, so the next boot launches the run instead of draining a process that never started.

use super::model::TaskExecutionAdapter;
use crate::master_run::{TurnCancelled, TurnLetGo};
use charliebot_agents::start_gate::StartRefusedByStop;

/// Whether a launch error ends its launch without a failure: the let-go, the cancel, or the stop's start refusal.
pub(super) fn is_stop_return(error: &anyhow::Error) -> bool {
  error.downcast_ref::<TurnLetGo>().is_some()
    || error.downcast_ref::<TurnCancelled>().is_some()
    || error.downcast_ref::<StartRefusedByStop>().is_some()
}

impl TaskExecutionAdapter {
  /// Clears the process identity of a run whose agent start the stop refused. Other errors pass through unchanged.
  pub(super) async fn clear_refused_start(
    &self,
    session_id: &str,
    run_id: &str,
    error: &anyhow::Error,
  ) -> anyhow::Result<()> {
    if error.downcast_ref::<StartRefusedByStop>().is_none() {
      return Ok(());
    }
    tracing::info!(target: "charliebot_tasks", session_id, run_id, "run_start_refused_by_stop");
    self.features.store.clear_launch(session_id, run_id).await?;
    Ok(())
  }
}
