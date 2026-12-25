//! The withdrawal of a registered draft: one `draft_withdrawn` event, written under the draft's send lock, so that a
//! withdrawal and a send of one draft cannot both go through. No session wakes.

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_store::control_events::ACTOR_FIELD;
use serde_json::json;

use crate::error::DraftError;
use crate::lock;
use crate::log::{self, DraftState};

/// Withdraws one unsent draft. A draft that is withdrawn already stays as it is.
pub async fn withdraw_draft(
  features: &FeatureContext,
  session_id: &str,
  draft_id: &str,
  actor: &str,
) -> Result<(), DraftError> {
  let _guard = lock::acquire(session_id, draft_id).await;
  let events = features
    .store
    .load_all_facts_view_sync(session_id)
    .map_err(|error| DraftError::Internal(error.to_string()))?;
  match log::state(events.iter(), draft_id) {
    None => Err(DraftError::NotRegistered(format!(
      "draft {draft_id} is not registered in session {session_id}"
    ))),
    Some((_, DraftState::Sent { .. })) => Err(DraftError::AlreadySent(format!(
      "draft {draft_id} was already sent, so it cannot be withdrawn"
    ))),
    Some((_, DraftState::Replaced { replaced_by })) => Err(DraftError::Replaced(format!(
      "draft {draft_id} was replaced by draft {replaced_by}, so there is nothing to withdraw"
    ))),
    Some((_, DraftState::Withdrawn)) => Ok(()),
    Some((_, DraftState::Sendable | DraftState::Failed { .. } | DraftState::Unknown { .. })) => {
      let event = json!({
        "type": event_types::DRAFT_WITHDRAWN,
        ACTOR_FIELD: actor,
        log::DRAFT_ID: draft_id,
      });
      features
        .store
        .persist_and_broadcast(session_id, event)
        .await
        .map(|_| ())
        .map_err(|error| DraftError::Internal(error.to_string()))
    }
  }
}
