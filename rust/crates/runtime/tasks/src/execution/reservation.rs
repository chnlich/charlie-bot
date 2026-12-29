//! Which run a turn start reserves, named before it takes that run's lock.

use charliebot_core::text_repr;
use charliebot_store::{ChatEvent, StoreResult, control_events};

use super::TaskExecutionAdapter;
use crate::turn_merge;

/// The id of the run that a turn start reserves for `pending`: the batch it claims names it.
pub(super) fn dispatch_run_id(session_id: &str, pending: &[ChatEvent]) -> String {
  let mut input_ids = turn_merge::claimed_at_start(pending);
  input_ids.sort();
  let request_id = format!("dispatch:{}", text_repr::sha256_hex(&input_ids.join("\0")));
  control_events::stable_run_id(session_id, &request_id)
}

impl TaskExecutionAdapter {
  /// The launched run, else the run that the pending batch names. `None` with nothing to launch or claim.
  pub(super) fn predicted_run_id(
    &self,
    session_id: &str,
    launch_run_id: Option<&str>,
  ) -> StoreResult<Option<String>> {
    if let Some(id) = launch_run_id {
      return Ok(Some(id.to_string()));
    }
    let pending = self.dispatch.claimable_turn_inputs(session_id)?;
    Ok((!pending.is_empty()).then(|| dispatch_run_id(session_id, &pending)))
  }
}
