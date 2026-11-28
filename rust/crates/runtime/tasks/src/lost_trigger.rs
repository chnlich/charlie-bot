//! The hand-off of a manager turn that ended on a quota error while it held scheduled-trigger inputs.
//!
//! A turn claims its inputs when it starts, so a turn that ends on a quota error takes its scheduled trigger with it.
//! This module gives the owner the registry names (`features/cron`) those inputs and the recovery the failure states,
//! and the owner decides whether they run again. Every terminal quota end of a manager turn reports through here.

use charliebot_agents::pool_recovery;
use charliebot_core::event_types;
use charliebot_registry::lost_turn::LostTurn;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;

use crate::execution::TaskExecutionAdapter;

impl TaskExecutionAdapter {
  /// Hand the scheduled-trigger inputs that run `run_id` claimed to the registered owner, when the run's turn ended on
  /// a quota error. A run that claimed no trigger, or a server with no owner registered, reports nothing.
  pub(crate) async fn report_lost_trigger(&self, session_id: &str, run_id: &str, reason: &str) -> anyhow::Result<()> {
    let Some(on_lost) = self.features.registry.lost_trigger_observer() else { return Ok(()) };
    let run = self
      .features
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| anyhow::anyhow!("run {run_id} does not exist in session {session_id}"))?;
    let triggers: Vec<ChatEvent> = self
      .features
      .store
      .load_all_facts(session_id)?
      .into_iter()
      .filter(|event| is_claimed_trigger(event, &run.input_event_ids))
      .collect();
    if triggers.is_empty() {
      return Ok(());
    }
    let cfg = self.features.config.get()?;
    let meta = self.features.store.load_task_meta(session_id).await?;
    let resets_at = pool_recovery::earliest_recovery(&self.features, &cfg, &meta.backend)?;
    on_lost(
      &self.features,
      LostTurn {
        session_id: session_id.to_string(),
        run_id: run_id.to_string(),
        triggers,
        resets_at,
        reason: reason.to_string(),
      },
    )
    .await
  }
}

/// Whether `event` is a scheduled-trigger input that the run claimed.
fn is_claimed_trigger(event: &CompactValue, claimed: &[String]) -> bool {
  event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
    && event.get("id").and_then(CompactValue::as_str).is_some_and(|id| claimed.iter().any(|input| input == id))
}
