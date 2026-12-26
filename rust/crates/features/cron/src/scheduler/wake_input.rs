//! The scheduled-trigger input that wakes a session, and the start of its turn.

use charliebot_core::event_types;
use charliebot_store::StoreError;
use charliebot_store::control_events::ACTOR_SYSTEM;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::json;

use crate::error_chain::chain_text;

/// Stores one scheduled-trigger input in `session_id`. Returns `false` for an archived session, whose inputs are no
/// longer read.
pub(super) async fn admit_wake(
  tasks: &TaskRuntime,
  session_id: &str,
  input_id: &str,
  content: &str,
) -> anyhow::Result<bool> {
  let admitted = tasks
    .dispatch
    .admit_input(
      session_id,
      event_types::SCHEDULED_TRIGGER,
      content,
      ACTOR_SYSTEM,
      json!({(event_types::INPUT_ID): input_id}),
    )
    .await;
  match admitted {
    Ok(_) => Ok(true),
    Err(StoreError::Archived(_)) => {
      tracing::info!(session = %session_id, "scheduled_failure_wake_skipped_archived");
      Ok(false)
    }
    Err(error) => Err(error.into()),
  }
}

/// Starts the turn for a stored wake. A failure to start it is logged and leaves the input pending.
pub(super) async fn dispatch_wake(tasks: &TaskRuntime, session_id: &str) {
  if let Err(error) = tasks.dispatch.dispatch_pending(session_id).await {
    let error = chain_text(&tasks.features, &error.into());
    tracing::error!(session = %session_id, error = %error, "scheduled_failure_wake_dispatch_error");
  }
}
