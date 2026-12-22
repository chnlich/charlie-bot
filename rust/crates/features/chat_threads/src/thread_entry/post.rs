//! The reply-posting entries: the public faces of `post_reply_to_thread` — the plain post, the keyed send with the
//! caller's run start, and the stable-request-id variant the listeners call.

use std::sync::Arc;

use charliebot_session_api::Handles;
use serde_json::Value;

use super::post_reply_to_thread;
use crate::thread_base::{ThreadAdapter, ThreadReplyError};

/// Post `text` to the session's thread and return the readback the CLI prints (`post_reply`). The text posts as
/// written. Refusals: 404 unknown session, 409 no platform thread, 422 blank text, 422 a file-server link the place's
/// members can read (`assert_no_file_server_links`), and the gate's refusals of `reply::judge_reply`: 412 unread
/// messages in the thread, 403 `operator_absent`, 409 `answered_message_missing`, 502 `thread_read_failed`. Each gate
/// refusal is recorded on the session and posts nothing. 502 also when a chunk exhausted its retries or a picture did
/// not share (nothing is persisted then, and a reply with pictures takes its posts back).
pub async fn post_reply(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  text: &str,
) -> Result<Value, ThreadReplyError> {
  let _features = &handles.features;
  post_reply_with_caller_context(adapter, handles, session_id, text, None, None).await
}

/// Post a keyed reply with the caller's run start time for Discord's content lookup.
pub async fn post_reply_with_caller_context(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
  run_started_at: Option<&str>,
) -> Result<Value, ThreadReplyError> {
  let _features = &handles.features;
  post_reply_to_thread(
    adapter,
    handles,
    session_id,
    text,
    None,
    request_id,
    run_started_at,
    &[],
    None,
  )
  .await
}

/// Post one reply while retaining the caller's stable request id for delivery.
pub async fn post_reply_with_request_id(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  text: &str,
  request_id: Option<&str>,
) -> Result<Value, ThreadReplyError> {
  let _features = &handles.features;
  post_reply_with_caller_context(adapter, handles, session_id, text, request_id, None).await
}
