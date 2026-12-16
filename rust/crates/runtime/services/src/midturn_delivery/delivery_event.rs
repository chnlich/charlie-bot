use anyhow::{Context, bail};
use charliebot_core::event_types;
use serde_json::Value;

use super::DeliveryState;

impl DeliveryState {
  /// Waits for an in-flight stdin write before allowing its delivery receipt to reach chat. The codec can observe an
  /// earlier response while a later write is still pending, so the write result decides whether that receipt counts.
  pub async fn delivery_event_is_committed(&self, event: &Value) -> anyhow::Result<bool> {
    if event.get("type").and_then(Value::as_str) != Some(event_types::INPUT_DELIVERED) {
      return Ok(true);
    }
    let run_id = event
      .get(event_types::RUN_ID)
      .and_then(Value::as_str)
      .with_context(|| format!("a delivery event for Run {} has no Run id", self.run_id))?;
    if run_id != self.run_id {
      bail!("input delivery for Run {run_id} reached Run {}", self.run_id);
    }
    let input_id = event
      .get(event_types::INPUT_EVENT_ID)
      .and_then(Value::as_str)
      .with_context(|| format!("a delivery event for Run {} has no input id", self.run_id))?;
    let _writer = self.writer.lock().await;
    let ledger = self.ledger.lock().expect("mid-turn ledger mutex is not poisoned");
    Ok(ledger.inputs_by_key.values().any(|inputs| inputs.iter().any(|id| id == input_id)))
  }
}
