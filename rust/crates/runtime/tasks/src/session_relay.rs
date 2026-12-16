//! The session-message relay's request model and sender rules, behind `charliebot session send`.
//!
//! The sender is the verified caller: the run token's session, or the operator's caller-session header. The body never
//! names a sender. A message sent `no_wake` is queued through `dispatch::deferred_delivery` and starts no turn. A
//! message from a running manager reopens an archived manager below it (`dispatch::archived_relay`); a `no_wake` message
//! reopens nothing.

use charliebot_core::event_types;
use charliebot_store::StoreResult;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::dispatch::{Dispatcher, deferred_delivery};

/// The session-message request's field naming the task that receives the message.
pub const SESSION_MESSAGE_TARGET_SESSION_ID_FIELD: &str = "target_session_id";

/// The session-message request's optional field that sends the message without waking the target.
pub const SESSION_MESSAGE_NO_WAKE_FIELD: &str = event_types::NO_WAKE;

/// The detail of a session message whose request names no caller: neither a run token nor a caller-session header.
pub const NO_CALLER_SESSION_DETAIL: &str =
  "the session message names no caller: the request has neither a run token nor a caller-session header";

/// The body of a session-message request. `no_wake` sends the message without waking the target.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionMessageRequest {
  pub target_session_id: String,
  pub content: String,
  #[serde(default)]
  pub no_wake: bool,
}

/// Admit a `--no-wake` session message from `sender_id`: stored for the target's next turn, with no turn started.
pub async fn queue_no_wake(
  dispatch: &Dispatcher,
  request: &SessionMessageRequest,
  sender_id: &str,
  mut fields: Value,
) -> StoreResult<Value> {
  let (target, content) = (&request.target_session_id, &request.content);
  deferred_delivery::mark_deferred(&mut fields)?;
  dispatch.admit_session_message(target, content, sender_id, fields).await?;
  tracing::info!(
    target: "charliebot_tasks",
    target_session = %target,
    content_chars = content.chars().count(),
    "session_message_queued_no_wake"
  );
  Ok(json!({ "status": "queued" }))
}
