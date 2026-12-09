//! A session's stored status, and the row data an ancestor's read keeps for one open descendant. A leaf of the status
//! module: the status read and the descendant isolation both use it, so neither imports the other.

use charliebot_core::event_types::WEB_STATUS;
use charliebot_store::metadata::SessionMetadata;
use serde_json::Value;

use crate::reply::WebReplyError;
use crate::status_record::WebStatus;

/// One open descendant that holds a stored status, as an ancestor's status read lists it.
pub(super) struct StatusDescendant {
  pub(super) session_id: String,
  pub(super) metadata: SessionMetadata,
  pub(super) status: WebStatus,
  pub(super) clicked: Vec<String>,
  /// The compact `Pool → Member` label the row shows, for a session whose backend is a pool; `None` for one option.
  pub(super) backend_label: Option<String>,
}

/// The status a session stores, or `None` before its first set.
pub(super) fn stored_status(meta: &SessionMetadata) -> Result<Option<WebStatus>, WebReplyError> {
  match meta.extra.get(WEB_STATUS) {
    None | Some(Value::Null) => Ok(None),
    Some(value) => Ok(Some(serde_json::from_value(value.clone()).map_err(|error| {
      WebReplyError::Failed(anyhow::anyhow!("session {} holds an unreadable web status: {error}", meta.id))
    })?)),
  }
}
