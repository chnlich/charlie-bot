//! The session-message relay's request model and sender rules, behind `charliebot session send`.
//!
//! The sender is the verified caller: the run token's session, or the operator's caller-session header. The body never
//! names a sender. Only the target's task parent may mark a message idle; the mark keeps the target waiting for its next
//! message, and the pending-wake check in `charliebot_web_reply::parent_idle` reads it.

use axum::response::Response;
use charliebot_compat::request_body::{BodyModel, Field, FieldType, RequestBody};
use charliebot_core::event_types;
use charliebot_store::metadata::SessionMetadata;
use serde_json::{Value, json};

/// The session-message request's field naming the task that receives the message.
pub const SESSION_MESSAGE_TARGET_SESSION_ID_FIELD: &str = "target_session_id";

/// The session-message request's optional field that marks the message idle. The route refuses it from any sender but
/// the target's task parent.
pub const SESSION_MESSAGE_IDLE_FIELD: &str = "idle";

/// The detail of a session message whose request names no caller: neither a run token nor a caller-session header.
pub const NO_CALLER_SESSION_DETAIL: &str =
  "the session message names no caller: the request has neither a run token nor a caller-session header";

/// The detail of an idle session message from a sender that is not the target's task parent.
pub const IDLE_FROM_NON_PARENT_DETAIL: &str = "only the target's task parent may send an idle message";

const SESSION_MESSAGE_BODY_FIELDS: &[Field] = &[
  Field::required(SESSION_MESSAGE_TARGET_SESSION_ID_FIELD, FieldType::String),
  Field::required("content", FieldType::String),
  Field::optional(SESSION_MESSAGE_IDLE_FIELD, FieldType::Boolean),
];
const SESSION_MESSAGE_BODY: BodyModel = BodyModel::required(SESSION_MESSAGE_BODY_FIELDS).forbid_extra();

/// One validated session-message body.
pub struct SessionMessageRequest {
  pub target_session_id: String,
  pub content: String,
  pub idle: bool,
}

/// Validates the body of a session-message request.
pub fn parse_session_message_request(body: &RequestBody) -> Result<SessionMessageRequest, Box<Response>> {
  let values = body.validate(&SESSION_MESSAGE_BODY)?;
  let values = values.expect("a required request body validates to an object");
  Ok(SessionMessageRequest {
    target_session_id: values[SESSION_MESSAGE_TARGET_SESSION_ID_FIELD]
      .as_str()
      .expect("validated target_session_id is a string")
      .to_string(),
    content: values["content"].as_str().expect("validated content is a string").to_string(),
    idle: values.get(SESSION_MESSAGE_IDLE_FIELD).and_then(Value::as_bool).unwrap_or(false),
  })
}

/// Whether `sender_id` may send an idle message to `target`: only the target's task parent may.
pub fn may_send_idle(target: &SessionMetadata, sender_id: &str) -> bool {
  target.task_parent_id.as_deref() == Some(sender_id)
}

/// The nested `fields` object of an admitted session message. An idle message carries the `idle` key, and the admitted
/// event keeps it.
pub fn idle_fields(idle: bool) -> Value {
  if idle { json!({ (event_types::IDLE): true }) } else { json!({}) }
}
