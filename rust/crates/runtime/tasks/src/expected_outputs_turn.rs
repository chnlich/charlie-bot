//! The turn-end check that hands a worker's missing declared outputs back to it in the turn that is ending. The close
//! checks the same outputs again after the run exits, so it stays the final gate.

use std::sync::Arc;

use anyhow::Context;
use charliebot_services::turn::{CheckResult, TurnContribution, TurnInput};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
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

/// Blocks the turn while the run's declared outputs are missing and [`may_hand_back`](crate::turn_handbacks::may_hand_back) allows it, and passes otherwise.
/// The close pauses on the same pending-trigger count and settles a failed run's outputs, so it stays the gate.
async fn check_outputs(
  features: &FeatureContext,
  input: &TurnInput,
) -> anyhow::Result<CheckResult> {
  if !crate::turn_handbacks::may_hand_back(features, input)? {
    return Ok(CheckResult::Pass);
  }
  let store = &features.store;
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
