//! The confirmation of a web session's stored status: the time that a confirm stamps on the stored record, and the
//! notice that tells each status page to read the status again.
//!
//! `status.rs` calls `stamp` from a confirm, and `notify_pages` from a confirm and from a set.

use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_store::control_events::SOURCE_SESSION_ID_FIELD;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::session_channel;
use charliebot_store::{Store, StoreError, StoreResult};
use serde_json::{Map, json};

use super::stored::{OWNER, STATUS_FIELD, payload_of, stored_status_written};
use crate::reply::WebReplyError;
use crate::status_record::{WebStatus, mask_thread_waiting};

/// The non-persisted frame a status page receives when a session of its subtree sets or confirms its status
/// (`SUBTREE_NOTICE_TYPE`): an ancestor's page on a set or a confirm, and the session's own page on a confirm, since a
/// set already reaches the own page as a `web_status` message.
pub(super) const SUBTREE_NOTICE_TYPE: &str = charliebot_core::event_types::WEB_STATUS_SUBTREE;

/// Store the confirmation time on the session's stored status and return the status as its readers see it, or `None`
/// when the session stores no status: no item then holds a time to refresh. The write keeps every field as the file
/// holds it, so a thread session's stored items stay until its next status set, while the returned status counts them
/// as none as every read does. The read runs under the control lock, so the write keeps any status that a set stored
/// before it.
pub(super) async fn stamp(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Option<WebStatus>, WebReplyError> {
  // Read ahead of the lock; the read under it decides.
  let _ = features.store.read_metadata_fresh(session_id);
  let guard = features.store.control_lock().await;
  let meta = features.store.get_session(session_id).await?.ok_or_else(|| {
    WebReplyError::Failed(anyhow::anyhow!("{}", StoreError::session_not_found(session_id)))
  })?;
  let Some(mut status) = stored_status_written(&meta)? else {
    return Ok(None);
  };
  status.confirmed_at = Some(UtcDateTime::now());
  let values = Map::from_iter([(STATUS_FIELD.to_string(), payload_of(&status))]);
  features.store.update_task_slot_fields_locked(&guard, session_id, OWNER, values).await?;
  mask_thread_waiting(&mut status, &meta);
  Ok(Some(status))
}

/// Send the subtree notice of `session_id` to the page of each ancestor, and to its own page when `own_page` is set. A
/// page that receives the notice re-reads the status it shows.
pub(crate) async fn notify_pages(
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

/// The task-tree reads run off the runtime's worker threads, never on the async worker.
async fn tree_read<T, F>(store: &Arc<Store>, read: F) -> Result<T, WebReplyError>
where
  T: Send + 'static,
  F: FnOnce(&Store) -> StoreResult<T> + Send + 'static,
{
  let store = Arc::clone(store);
  let answer = tokio::task::spawn_blocking(move || read(&store)).await;
  let answer = answer.map_err(|error| anyhow::anyhow!("a task-tree read stopped: {error}"))?;
  Ok(answer?)
}

async fn ancestor_ids(store: &Arc<Store>, session_id: &str) -> Result<Vec<String>, WebReplyError> {
  let session_id = session_id.to_string();
  tree_read(store, move |store| store.ancestor_ids(&session_id)).await
}
