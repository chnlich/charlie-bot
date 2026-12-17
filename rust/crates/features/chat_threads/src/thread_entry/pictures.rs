//! The picture step of a thread reply. The pictures upload before the reply text posts. They share into the thread
//! after the text posts and before the reply is recorded. A refused share, or a text chunk that fails after an earlier
//! chunk posted, takes the reply's posts back when the reply has pictures, so the thread keeps none of a failed reply.
//! A reply that attaches no picture makes no call to the adapter.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::thread_base::{ThreadAdapter, ThreadReplyError};

/// The ids of the pictures uploaded for a reply, in order. Empty when the reply attaches none.
pub(super) async fn upload(
  adapter: &Arc<dyn ThreadAdapter>,
  pictures: &[PathBuf],
) -> Result<Vec<String>, ThreadReplyError> {
  if pictures.is_empty() {
    return Ok(Vec::new());
  }
  adapter.upload_pictures(pictures).await
}

/// The permalinks of the uploaded pictures once they are shared into the thread `address` names. Empty when the reply
/// attaches none. A refused share takes back the reply's posts `post_keys` names, and the refusal says what became of
/// them.
pub(super) async fn share(
  adapter: &Arc<dyn ThreadAdapter>,
  address: &Value,
  file_ids: &[String],
  post_keys: &[String],
) -> Result<Vec<String>, ThreadReplyError> {
  if file_ids.is_empty() {
    return Ok(Vec::new());
  }
  match adapter.share_pictures(address, file_ids).await {
    Ok(links) => Ok(links),
    Err(refusal) => Err(take_back(adapter, address, post_keys, refusal).await),
  }
}

/// The refusal of a text chunk that the platform did not accept, after the chunks before it posted. A reply with
/// pictures takes back the posts `post_keys` names: the chunks up to and including the refused one. A reply without
/// pictures keeps its posts, and gets `refusal` as it is.
pub(super) async fn refuse_chunk(
  adapter: &Arc<dyn ThreadAdapter>,
  address: &Value,
  post_keys: &[String],
  picture_ids: &[String],
  refusal: ThreadReplyError,
) -> ThreadReplyError {
  if picture_ids.is_empty() {
    return refusal;
  }
  take_back(adapter, address, post_keys, refusal).await
}

/// Adds the permalinks of the shared pictures to the reply's readback. A reply without pictures keeps its readback
/// unchanged.
pub(super) fn add_links(readback: &mut Value, links: &[String]) {
  if !links.is_empty() {
    readback["pictures"] = json!(links);
  }
}

/// Deletes the posts `post_keys` names from the thread and returns `refusal` with what became of them: the reply's
/// posts are gone from the thread, or each post whose delete failed, with its reason. A key with no message in the
/// thread was never accepted, so it has nothing to take back.
async fn take_back(
  adapter: &Arc<dyn ThreadAdapter>,
  address: &Value,
  post_keys: &[String],
  refusal: ThreadReplyError,
) -> ThreadReplyError {
  let mut stays = Vec::new();
  for post_key in post_keys {
    if let Err(error) = adapter.retract_post(address, post_key).await {
      stays.push(format!("{post_key} ({error:#}) stays in the thread"));
    }
  }
  let outcome = if stays.is_empty() {
    "the posts of this reply were taken back, so nothing of it stays in the thread".to_string()
  } else {
    let event = format!("{}_take_back_failed", adapter.platform().name);
    let thread = adapter.log_fields(address);
    tracing::error!(%event, thread = %thread, stays = %stays.join("; "));
    format!("the posts of this reply could not all be taken back: {}", stays.join("; "))
  };
  ThreadReplyError::refused(refusal.status, format!("{refusal}; {outcome}"))
}
