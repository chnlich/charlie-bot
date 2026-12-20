//! The per-task entries of a bound session's schedule slots.

use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::TASK_SCHEDULE_SLOTS;
use serde_json::Value;

/// Merge `values` into one task's entry of the session's schedule slots. The other tasks bound to the session keep
/// their entries.
pub(crate) async fn update_task_slot(
  features: &FeatureContext,
  session_id: &str,
  task_name: &str,
  values: Value,
) -> anyhow::Result<()> {
  let values = values
    .as_object()
    .cloned()
    .ok_or_else(|| anyhow::anyhow!("task slot updates must be an object"))?;
  features
    .store
    .update_slot_entry_fields(session_id, "cron", TASK_SCHEDULE_SLOTS, task_name, values)
    .await?;
  Ok(())
}
