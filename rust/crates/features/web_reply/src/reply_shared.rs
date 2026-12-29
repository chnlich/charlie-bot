//! The web reply's shared definitions that `reply`, `reply_history` and `audit` all use: the error the routes answer
//! with, and the event-fact lookups a reply's history checks read.

use axum::http::StatusCode;
use charliebot_core::event_types::{AGENT_MESSAGE, EventFields, NUDGE_OF, USER, WEB_REPLY};
use charliebot_services::FeatureContext;
use charliebot_store::{SESSION_NOT_FOUND_DETAIL, StoreError};

/// A refused web reply or status write, or a failure the route answers as an unhandled exception.
#[derive(Debug)]
pub enum WebReplyError {
  /// `WebReplyError`: the HTTP status and the detail the route answers with. Nothing is recorded or stored.
  Refused { status: StatusCode, detail: String },
  /// An unexpected failure of a store read or write.
  Failed(anyhow::Error),
}

impl WebReplyError {
  /// A refusal that answers `status` with `detail`.
  pub fn refused(status: StatusCode, detail: impl Into<String>) -> Self {
    Self::Refused { status, detail: detail.into() }
  }
}

impl From<StoreError> for WebReplyError {
  fn from(error: StoreError) -> Self {
    Self::Failed(error.into())
  }
}

impl From<anyhow::Error> for WebReplyError {
  fn from(error: anyhow::Error) -> Self {
    Self::Failed(error)
  }
}

/// Refuses an unknown session with 404.
pub(crate) async fn require_session(
  features: &FeatureContext,
  session_id: &str,
) -> Result<(), WebReplyError> {
  features
    .store
    .get_session(session_id)
    .await?
    .map(|_| ())
    .ok_or_else(|| WebReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))
}

/// The nudge's `nudge_of`: the user message an audit nudge was posted for, or `None` for any other event.
pub fn nudge_of(event: &impl EventFields) -> Option<String> {
  if event.field("type").and_then(EventFields::as_str_field) != Some(AGENT_MESSAGE) {
    return None;
  }
  event
    .field(WEB_REPLY)
    .and_then(|record| record.field(NUDGE_OF))
    .and_then(EventFields::as_str_field)
    .map(str::to_string)
}

/// The user message that an input answers: the message itself, or the message its nudge was posted for; `None` for any
/// other event.
pub fn answered_user_id(event: &impl EventFields) -> Option<String> {
  if event.field("type").and_then(EventFields::as_str_field) == Some(USER) {
    return event.field("id").and_then(EventFields::as_str_field).map(str::to_string);
  }
  nudge_of(event)
}

/// Record `text` as the session's web reply and return the readback the CLI prints.
///
/// Accepted text is recorded exactly as written. The language check compares it with the text of every user message the
/// running turn received, replies posted earlier in the turn included. The check holds the text unless `keep_language`,
/// the agent's reason for posting it as written, is given; the reason is then recorded on the reply. User-text refusals
/// give a correction and its purpose so the writer can fix the text. A refusal records nothing and marks nothing.
pub const REPLY_SHA256: &str = charliebot_tasks::cold_read::REPLY_SHA256_FIELD;
/// The event field that holds an item's text digest, which the item cold reads and the status records share.
pub const ITEM_SHA256: &str = "item_sha256";
/// The event field that holds a draft card's body digest, which the draft cold reads of one card share.
pub const DRAFT_SHA256: &str = "draft_sha256";

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn the_nudge_of_reads_only_an_agent_message() {
    let nudge = json!({"type": AGENT_MESSAGE, "web_reply": {"nudge_of": "u1"}});
    assert_eq!(nudge_of(&nudge).as_deref(), Some("u1"));
    assert_eq!(nudge_of(&json!({"type": USER, "web_reply": {"nudge_of": "u1"}})), None);
    assert_eq!(nudge_of(&json!({"type": AGENT_MESSAGE})), None);
  }
}
