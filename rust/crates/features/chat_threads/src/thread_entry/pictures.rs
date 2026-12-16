//! The picture step of a thread reply. The pictures upload before the reply text posts, and share into the thread after
//! the text is recorded. A reply that attaches no picture makes no call to the adapter.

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
/// attaches none.
pub(super) async fn share(
  adapter: &Arc<dyn ThreadAdapter>,
  address: &Value,
  file_ids: &[String],
) -> Result<Vec<String>, ThreadReplyError> {
  if file_ids.is_empty() {
    return Ok(Vec::new());
  }
  adapter.share_pictures(address, file_ids).await
}

/// Adds the permalinks of the shared pictures to the reply's readback. A reply without pictures keeps its readback
/// unchanged.
pub(super) fn add_links(readback: &mut Value, links: &[String]) {
  if !links.is_empty() {
    readback["pictures"] = json!(links);
  }
}
