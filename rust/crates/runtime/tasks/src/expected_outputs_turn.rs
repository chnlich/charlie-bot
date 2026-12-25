//! The turn-end check that hands a worker's missing declared outputs back to it in the turn that is ending. The close
//! checks the same outputs again after the run exits, so it stays the final gate.

use std::sync::Arc;

use anyhow::Context;
use charliebot_services::turn::{CheckResult, TurnContribution, TurnInput};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::{layout, trigger_files};
use futures_util::future::BoxFuture;

use crate::expected_outputs::{self, TURN_END_CHECK};

/// Registers the outputs check as a turn contribution. The tasks package and the recovery test stack register it here.
pub fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.turn_contribution("expected_outputs", Arc::new(ExpectedOutputsTurn))
}

/// The contribution that answers `expected-outputs` for worker sessions. A manager session declares no outputs, so its
/// turns do not reach the check.
pub struct ExpectedOutputsTurn;

impl TurnContribution for ExpectedOutputsTurn {
  fn applies_to_turn(
    &self,
    _features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    Ok(meta.profile == TaskProfile::Worker)
  }

  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &[TURN_END_CHECK]
  }

  fn run_turn_end_check<'a>(
    &'a self,
    name: &'a str,
    features: &'a Arc<FeatureContext>,
    input: &'a TurnInput,
  ) -> BoxFuture<'a, anyhow::Result<CheckResult>> {
    Box::pin(async move {
      match name {
        TURN_END_CHECK => check_outputs(features, input).await,
        other => {
          anyhow::bail!("the expected-outputs contribution answers no turn-end check named {other}")
        }
      }
    })
  }
}

/// Blocks the turn while the run's declared outputs are missing and the session has no pending trigger, and passes
/// otherwise. A worker with a pending trigger is waiting for its wake, so its turn ends and the close, which pauses on
/// the same trigger count, stays the gate. An unreadable trigger file counts as not pending, so a read error cannot
/// pass the check. A turn whose exit is not judged passes: a failed run gets no handback, and the close settles its
/// outputs as it always has.
async fn check_outputs(
  features: &FeatureContext,
  input: &TurnInput,
) -> anyhow::Result<CheckResult> {
  if !input.exit_is_judged() {
    return Ok(CheckResult::Pass);
  }
  let store = &features.store;
  // A task that is no longer open was cancelled or closed, and its run gets no handback.
  if store.task_state(&input.session_id)? != "open" {
    return Ok(CheckResult::Pass);
  }
  let triggers_dir = layout::triggers_dir(&store.session_dir(&input.session_id));
  if trigger_files::pending_trigger_state(triggers_dir).0 > 0 {
    return Ok(CheckResult::Pass);
  }
  let meta = store.load_meta(&input.session_id).await?.with_context(|| {
    format!("session {} has no metadata for its turn-end check", input.session_id)
  })?;
  let run = store.read_run_sync(&input.session_id, &input.run_id)?.with_context(|| {
    format!("run {} is not recorded in session {}", input.run_id, input.session_id)
  })?;
  if crate::worker_blocker::read_report(&store.run_dir(&meta.id, &run.id))?.is_some() {
    return Ok(CheckResult::Pass);
  }
  let unmet = expected_outputs::unmet_for_run(store, &meta, &run).await?;
  if unmet.is_empty() {
    Ok(CheckResult::Pass)
  } else {
    Ok(CheckResult::Block(expected_outputs::handback_reason(&unmet)))
  }
}
