//! A status set's checks run before the control lock. This holds what they read and what they produced.

use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_store::FileIdentity;
use charliebot_store::metadata::SessionMetadata;
use serde_json::Value;

use super::WebStatus;
use crate::reply_shared::WebReplyError;
use crate::status_patch::StatusPatch;

/// The turn includes inputs from the running manager record, even before a history event names them.
#[derive(PartialEq)]
pub(super) struct StatusSources {
  history: Option<FileIdentity>,
  metadata: Option<Arc<SessionMetadata>>,
  records: u64,
}

impl StatusSources {
  pub(super) fn read(features: &FeatureContext, session_id: &str) -> Result<Self, WebReplyError> {
    Ok(Self {
      history: features.store.history_identity(session_id)?,
      metadata: features.store.get_session_cached_or_read_sync(session_id)?,
      records: features.store.session_records_generation(session_id),
    })
  }

  /// Whether `checked` still stands under the control lock. Linked plans and pending requests have no session
  /// generation, so a set that depends on them is checked again.
  pub(super) fn still_holds(
    &self,
    features: &FeatureContext,
    session_id: &str,
    patch: &StatusPatch,
    checked: &PreparedStatus,
  ) -> Result<bool, WebReplyError> {
    Ok(
      checked.status.waiting.is_empty()
        && !patch.remaining.as_ref().is_some_and(Vec::is_empty)
        && Self::read(features, session_id)? == *self,
    )
  }
}

/// A checked status that is ready to store.
pub(super) struct PreparedStatus {
  pub(super) status: WebStatus,
  pub(super) payload: Value,
  pub(super) changed: Vec<&'static str>,
  pub(super) goal_in_patch: bool,
  pub(super) goal_changed: bool,
  pub(super) missing: bool,
}
