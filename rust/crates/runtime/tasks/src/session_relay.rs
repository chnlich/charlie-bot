//! The session-message relay's request model and sender rules, behind `charliebot session send`.
//!
//! The sender is the verified caller: the run token's session, or the operator's caller-session header. The body never
//! names a sender. A message sent `no_wake` is queued through `dispatch::deferred_delivery` and starts no turn.

use axum::response::Response;
use charliebot_compat::request_body::{BodyModel, Field, FieldType, RequestBody};
use charliebot_core::event_types;
use charliebot_store::StoreResult;
use charliebot_store::control_events::ACTOR_AGENT;
use serde_json::{Value, json};

use crate::dispatch::{Dispatcher, deferred_delivery};

/// The session-message request's field naming the task that receives the message.
pub const SESSION_MESSAGE_TARGET_SESSION_ID_FIELD: &str = "target_session_id";

/// The session-message request's optional field that sends the message without waking the target.
pub const SESSION_MESSAGE_NO_WAKE_FIELD: &str = event_types::NO_WAKE;

/// The detail of a session message whose request names no caller: neither a run token nor a caller-session header.
pub const NO_CALLER_SESSION_DETAIL: &str =
  "the session message names no caller: the request has neither a run token nor a caller-session header";

const SESSION_MESSAGE_BODY_FIELDS: &[Field] = &[
  Field::required(SESSION_MESSAGE_TARGET_SESSION_ID_FIELD, FieldType::String),
  Field::required("content", FieldType::String),
  Field::optional(SESSION_MESSAGE_NO_WAKE_FIELD, FieldType::Boolean),
];
const SESSION_MESSAGE_BODY: BodyModel = BodyModel::required(SESSION_MESSAGE_BODY_FIELDS).forbid_extra();

/// One validated session-message body.
pub struct SessionMessageRequest {
  pub target_session_id: String,
  pub content: String,
  pub no_wake: bool,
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
    no_wake: values.get(SESSION_MESSAGE_NO_WAKE_FIELD).and_then(Value::as_bool).unwrap_or(false),
  })
}

/// Admit a `--no-wake` session message: stored for the target's next turn, with no turn started.
pub async fn queue_no_wake(
  dispatch: &Dispatcher,
  request: &SessionMessageRequest,
  mut fields: Value,
) -> StoreResult<Value> {
  let (target, content) = (&request.target_session_id, &request.content);
  deferred_delivery::mark_deferred(&mut fields)?;
  dispatch.admit_input(target, event_types::AGENT_MESSAGE, content, ACTOR_AGENT, fields).await?;
  tracing::info!(
    target: "charliebot_tasks",
    target_session = %target,
    content_chars = content.chars().count(),
    "session_message_queued_no_wake"
  );
  Ok(json!({ "status": "queued" }))
}
