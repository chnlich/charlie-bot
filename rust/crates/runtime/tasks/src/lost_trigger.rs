//! The hand-off of a manager turn that ended on a quota error while it held scheduled-trigger inputs.
//!
//! A turn claims its inputs when it starts, so a turn that ends on a quota error takes its scheduled trigger with it.
//! This module gives the owner the registry names (`features/cron`) those inputs and the recovery the failure states,
//! and the owner decides whether they run again. Every terminal quota end of a manager turn reports through here.

use charliebot_agents::pool_recovery;
use charliebot_core::event_types;
use charliebot_services::lost_turn::LostTurn;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;

use crate::execution::TaskExecutionAdapter;
use crate::refused_turn;

impl TaskExecutionAdapter {
  /// Report a manager turn that ended on a quota error. A turn that never launched its process tells its parent first
  /// (`refused_turn`). Then the scheduled-trigger inputs that run `run_id` claimed go to the registered owner. A run
  /// that claimed no trigger, or a server with no owner registered, hands nothing over.
  pub(crate) async fn report_lost_trigger(
    &self,
    session_id: &str,
    run_id: &str,
    reason: &str,
  ) -> anyhow::Result<()> {
    let run = self
      .features
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| anyhow::anyhow!("run {run_id} does not exist in session {session_id}"))?;
    let inputs = refused_turn::claimed_inputs(&self.features, session_id, &run)?;
    refused_turn::notify_unstarted_turn(
      &self.features,
      &self.dispatch,
      session_id,
      &run,
      reason,
      &inputs,
    )
    .await?;
    let Some(on_lost) = self.features.hooks.lost_trigger_observer() else { return Ok(()) };
    let triggers: Vec<ChatEvent> = inputs.into_iter().filter(is_scheduled_trigger).collect();
    if triggers.is_empty() {
      return Ok(());
    }
    let cfg = self.features.config.get()?;
    let meta = self.features.store.load_task_meta(session_id).await?;
    let resets_at = pool_recovery::earliest_recovery(&self.pool, &cfg, &meta.backend)?;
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

/// Whether `event` is a scheduled-trigger input.
fn is_scheduled_trigger(event: &ChatEvent) -> bool {
  event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
}
