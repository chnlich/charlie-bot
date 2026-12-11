//! The confirmation of a web session's stored status: the time that a confirm stamps on the stored record, and the
//! notice that tells each status page to read the status again.
//!
//! `status.rs` calls `stamp` from a confirm, and `notify_pages` from a confirm and from a set.

use charliebot_registry::FeatureContext;
use charliebot_store::control_events::SOURCE_SESSION_ID_FIELD;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::session_channel;
use serde_json::{Map, json};

use super::{OWNER, STATUS_FIELD, SUBTREE_NOTICE_TYPE, ancestor_ids, payload_of, stored_status};
use crate::reply::WebReplyError;
use crate::status_record::WebStatus;

/// Store the confirmation time on the session's stored status and return the status it wrote, or `None` when the
/// session stores no status: no item then holds a time to refresh. The read runs under the control lock, so the write
/// keeps any status that a set stored before it.
pub(super) async fn stamp(features: &FeatureContext, session_id: &str) -> Result<Option<WebStatus>, WebReplyError> {
  let guard = features.store.control_lock().await;
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| WebReplyError::Failed(anyhow::anyhow!("session {session_id} not found")))?;
  let Some(mut status) = stored_status(&meta)? else {
    return Ok(None);
  };
  status.confirmed_at = Some(UtcDateTime::now());
  let values = Map::from_iter([(STATUS_FIELD.to_string(), payload_of(&status))]);
  features.store.update_task_slot_fields_locked(&guard, session_id, OWNER, values).await?;
  Ok(Some(status))
}

/// Send the subtree notice of `session_id` to the page of each ancestor, and to its own page when `own_page` is set. A
/// page that receives the notice re-reads the status it shows.
pub(super) async fn notify_pages(
  features: &FeatureContext,
  session_id: &str,
  own_page: bool,
) -> Result<(), WebReplyError> {
  let mut pages = ancestor_ids(&features.store, session_id).await?;
  if own_page {
    pages.insert(0, session_id.to_string());
  }
  for page_id in pages {
    let notice = json!({"type": SUBTREE_NOTICE_TYPE, (SOURCE_SESSION_ID_FIELD): session_id});
    features.store.broadcast(&session_channel(&page_id), notice).await?;
  }
  Ok(())
}
