//! Dispatch for a session under a closed ancestor: its input is refused and its queued runs settle.

use charliebot_store::{ChatEvent, StoreError, StoreResult};
use serde_json::{Map, Value, json};

use super::Dispatcher;

impl Dispatcher {
  /// Refuse input for a session under a closed ancestor. Each of its queued runs this home launched goes to the
  /// executor's launch path, which withholds and stops it, so none stays queued; a run another home launched stays
  /// queued and untouched (`skip_foreign_run`). The input stays in the session's history. The refusal names the closed
  /// ancestor.
  pub(super) async fn refuse_under_closed_ancestor(
    &self,
    mut decision: Map<String, Value>,
    session_id: &str,
    pending: &[ChatEvent],
    blocker: &str,
  ) -> StoreResult<Value> {
    let executor = self.executor.read().expect("dispatcher executor lock is not poisoned").clone();
    let facts = self.store.node_state(session_id)?;
    for run in self.store.list_run_records_sync(session_id)? {
      if run.pid.is_some()
        || run.sequence_ref.is_some()
        || facts.runs.terminal_outcome(&run.id)?.is_some()
        || facts.runs.stop_requested(&run.id, None)
        || self.store.skip_foreign_run(session_id, &run)?
      {
        continue;
      }
      let executor = executor
        .as_ref()
        .ok_or_else(|| StoreError::new(format!("queued run {} has no executor to settle it", run.id)))?;
      executor.launch(session_id, pending, Some(&run.id)).await?;
    }
    decision.insert("launch".to_string(), Value::Bool(false));
    decision.insert("reason".to_string(), json!(format!("{blocker}; input retained as history")));
    Ok(Value::Object(decision))
  }
}
