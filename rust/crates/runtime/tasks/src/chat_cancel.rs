//! The chat cancel: a stop request for each live run of a session, and the chat's notice when no run was live.

use charliebot_services::FeatureContext;
use charliebot_store::StoreResult;
use serde_json::json;

use crate::session_archive::{self, point};

/// Request a stop of each live run of `session_id` in turn, and return how many stops were requested. Each stop is a
/// durable fact that follows through to the run's process, so the caller runs this to its end: a caller that leaves
/// between two stops must not leave the later runs running.
pub async fn stop_live_runs(features: &FeatureContext, session_id: &str) -> StoreResult<usize> {
  let facts = features.store.node_state(session_id)?;
  let runs = features.store.list_run_records_sync(session_id)?;
  let mut requested = 0;
  for run in runs {
    // A finished run takes the stop only while its outside-stop continuation may still start.
    let finished = facts.runs.terminal_outcome(&run.id)?.is_some();
    let open = !finished || features.store.outside_stop_continuable(session_id, &run.id)?;
    if run.pid.is_none() || !open {
      continue;
    }
    if features
      .store
      .request_stop(session_id, &run.id, &format!("chat-cancel:{}", run.id))
      .await?
      .stop_requested
    {
      requested += 1;
    }
    session_archive::checkpoint(point::CHAT_CANCEL_STOPPED, session_id).await;
  }
  if requested == 0 {
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({ "type": charliebot_core::event_types::ASSISTANT_ERROR, "content": "No active master agent to cancel." }),
      )
      .await?;
  }
  Ok(requested)
}
