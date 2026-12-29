//! The launch errors that end a manager turn without a failure, and the run of a turn the server stop held back.

use std::fmt::{Display, Formatter};

use charliebot_agents::start_gate::StartRefusedByStop;
use charliebot_store::{Store, StoreResult};

#[derive(Debug)]
pub(crate) struct TurnCancelled;

impl Display for TurnCancelled {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("manager turn cancelled")
  }
}

impl std::error::Error for TurnCancelled {}

/// The error a covered cancellation leaves on its turn. The process keeps running in its detached transport, and the
/// next boot's reconcile settles the run, so the launch path records no failure for it.
#[derive(Debug)]
pub(crate) struct TurnLetGo;

impl Display for TurnLetGo {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("manager turn let go at shutdown; its process keeps running")
  }
}

impl std::error::Error for TurnLetGo {}

/// Whether a launch error ends its launch without a failure: the let-go, the cancel, or the stop's start refusal.
pub(crate) fn is_stop_return(error: &anyhow::Error) -> bool {
  error.downcast_ref::<TurnLetGo>().is_some()
    || error.downcast_ref::<TurnCancelled>().is_some()
    || error.downcast_ref::<StartRefusedByStop>().is_some()
}

/// Leaves the run of a turn whose agent start the stop refused for the next boot to launch: it releases the run's
/// mid-turn delivery and clears the process identity, which only a re-attached turn's ended process leaves behind.
pub(super) async fn hold_back_run(
  store: &Store,
  session_id: &str,
  run_id: &str,
) -> StoreResult<()> {
  charliebot_services::midturn_delivery::release_run(run_id);
  store.clear_launch(session_id, run_id).await?;
  Ok(())
}
