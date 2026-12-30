//! The bound delegation's side of the optional mark: while the quota is tight, a covered session starts a task's round
//! only when the user asked for it.

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::optional_pacing::{is_run_now_firing, tight_refusal};
use charliebot_store::CompactValue;
use charliebot_store::cron_ids::{RETRY_SUFFIX, parse_firing_ref};
use charliebot_store::metadata::UtcDateTime;

/// Why the bound round of `bound_task` under `session_id` does not start now, or `None`.
pub(crate) fn bound_round_refusal(
  features: &FeatureContext,
  session_id: &str,
  bound_task: &str,
  caller: &CallerIdentity,
) -> anyhow::Result<Option<String>> {
  let cfg = features.config.get()?;
  let Some(reason) = tight_refusal(&features.store, &cfg, session_id, UtcDateTime::now())? else {
    return Ok(None);
  };
  Ok((!user_asked(features, caller, bound_task)?).then_some(reason))
}

/// Whether the user sent the request, or the calling run's inputs hold a user message or a run-now of `bound_task`.
fn user_asked(
  features: &FeatureContext,
  caller: &CallerIdentity,
  bound_task: &str,
) -> anyhow::Result<bool> {
  if caller.is_operator() {
    return Ok(true);
  }
  // A call with the access key names no run, so nothing shows that the user asked.
  let Some(claims) = caller.claims() else { return Ok(false) };
  let run = features
    .store
    .read_run_sync(&claims.session_id, &claims.run_id)?
    .ok_or_else(|| anyhow::anyhow!("verified caller run {} disappeared", claims.run_id))?;
  let inputs = features
    .store
    .chat_events_by_ids_in_history_order_sync(&claims.session_id, &run.input_event_ids)?;
  for input in &inputs {
    let text = |field: &str| input.get(field).and_then(CompactValue::as_str).unwrap_or_default();
    if text("type") == event_types::USER {
      return Ok(true);
    }
    if text("type") == event_types::SCHEDULED_TRIGGER
      && let Some((task, firing)) = parse_firing_ref(text("id"))
      && task == bound_task
      && is_run_now_firing(firing.strip_suffix(RETRY_SUFFIX).unwrap_or(firing))?
    {
      return Ok(true);
    }
  }
  Ok(false)
}
