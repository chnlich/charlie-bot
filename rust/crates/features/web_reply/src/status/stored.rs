//! A session's stored status: its owner, its slot field, its encoding and decoding, and the row data an ancestor's read
//! keeps for one open descendant. A leaf of the status module that the status read, the confirmation and the descendant
//! isolation all use, so that none of them imports the status module back.

use charliebot_core::event_types::{WEB_REPLY, WEB_STATUS};
use charliebot_store::ClickRecord;
use charliebot_store::metadata::SessionMetadata;
use serde_json::Value;

use crate::reply::WebReplyError;
use crate::status_record::{WebStatus, read_stored, read_stored_written};

/// The owner the web reply package registers its metadata under.
pub const OWNER: &str = WEB_REPLY;

/// The metadata field that holds the status, under the owner.
pub(super) const STATUS_FIELD: &str = WEB_STATUS;

/// The status as its JSON serialization renders it.
pub(super) fn payload_of(status: &WebStatus) -> Value {
  serde_json::to_value(status).expect("a web status serializes to JSON")
}

/// One open descendant that holds a stored status, as an ancestor's status read lists it.
pub(super) struct StatusDescendant {
  pub(super) session_id: String,
  pub(super) metadata: SessionMetadata,
  pub(super) status: WebStatus,
  pub(super) clicked: Vec<ClickRecord>,
  /// The compact `Pool → Member` label the row shows, for a session whose backend is a pool; `None` for one option.
  pub(super) backend_label: Option<String>,
}

/// The status a session stores, or `None` before its first set.
pub(super) fn stored_status(meta: &SessionMetadata) -> Result<Option<WebStatus>, WebReplyError> {
  read_stored(meta).map_err(WebReplyError::Failed)
}

/// The stored status with every field as the file holds it: the confirm's write-back keeps the items a thread
/// session's reads count as none.
pub(super) fn stored_status_written(
  meta: &SessionMetadata,
) -> Result<Option<WebStatus>, WebReplyError> {
  read_stored_written(meta).map_err(WebReplyError::Failed)
}

/// The status error as the failure a caller outside this package reports.
pub(super) fn failure(error: WebReplyError) -> anyhow::Error {
  match error {
    WebReplyError::Refused { detail, .. } => anyhow::anyhow!("{detail}"),
    WebReplyError::Failed(error) => error,
  }
}
