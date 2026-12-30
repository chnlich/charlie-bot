//! Which history changes can alter a web reply's judgment.
//!
//! A reply's checks treat an appended event as a conflict unless the event is turn-internal backend output. The
//! allowlist below names that output. Every other event type, and every type the list does not name, is relevant.

use charliebot_core::event_types::{
  AI_TITLE, ASSISTANT, ATIS_LATCH, ATTACHMENT, COMMAND, COMMAND_LIFECYCLE, CONTEXT, COST_STATE,
  FILE_HISTORY_SNAPSHOT, FILE_WRITE, LAST_PROMPT, LISTENER_SUBTYPE, MESSAGE_SENT, MODE,
  OBSERVATION, PARENT_TOOL_USE_ID, PERMISSION_MODE, PR_LINK, QUEUE_OPERATION, RATE_LIMIT_EVENT,
  SESSION, SESSION_ATTACHED, SYSTEM, THINKING, THOUGHT, TOOL_PROGRESS, TOOL_RESULT, TOOL_USE,
  UPLOADED_FILES, USER,
};
use charliebot_core::text_repr::is_truthy;
use charliebot_store::control_events;
use charliebot_store::{ChatEvent, CompactValue};

/// Turn-internal execution, progress, streaming and metadata events, and the record of a `session send`. Their appends cannot change a reply's judgment.
const TURN_INTERNAL_TYPES: &[&str] = &[
  TOOL_PROGRESS,
  ASSISTANT,
  TOOL_USE,
  TOOL_RESULT,
  THINKING,
  THOUGHT,
  RATE_LIMIT_EVENT,
  COMMAND_LIFECYCLE,
  COMMAND,
  FILE_WRITE,
  OBSERVATION,
  CONTEXT,
  FILE_HISTORY_SNAPSHOT,
  COST_STATE,
  AI_TITLE,
  LAST_PROMPT,
  MODE,
  PERMISSION_MODE,
  PR_LINK,
  QUEUE_OPERATION,
  SESSION,
  SESSION_ATTACHED,
  ATIS_LATCH,
  ATTACHMENT,
  MESSAGE_SENT,
];

/// The relevance predicate of one request. The request's own event is always relevant, so a concurrent duplicate of
/// the same request resolves as a replay.
pub(crate) fn relevance(
  session_id: &str,
  request_id: Option<&str>,
) -> impl FnMut(&ChatEvent) -> bool {
  let target =
    request_id.map(|request_id| control_events::stable_request_event_id(session_id, request_id));
  move |event| is_relevant_web_reply_change(event, target.as_deref())
}

fn is_relevant_web_reply_change(event: &ChatEvent, target_event_id: Option<&str>) -> bool {
  if target_event_id
    .is_some_and(|target| event.get("id").and_then(CompactValue::as_str) == Some(target))
  {
    return true;
  }
  !is_turn_internal(event)
}

fn is_turn_internal(event: &ChatEvent) -> bool {
  match event.get("type").and_then(CompactValue::as_str) {
    Some(SYSTEM) => event.get("subtype").and_then(CompactValue::as_str) != Some(LISTENER_SUBTYPE),
    Some(USER) => is_backend_user_line(event),
    Some(event_type) => TURN_INTERNAL_TYPES.contains(&event_type),
    None => false,
  }
}

/// A backend line wrapped as `user`: a subagent transcript line, or a tool result with no operator text. An operator
/// message has string content, or uploads files with no content.
fn is_backend_user_line(event: &ChatEvent) -> bool {
  let has_parent = event.get(PARENT_TOOL_USE_ID).is_some_and(is_truthy);
  let message_without_content = event.get("message").is_some()
    && event.get("content").is_none()
    && !event.get(UPLOADED_FILES).is_some_and(is_truthy);
  let non_string_content = event.get("content").is_some_and(|content| content.as_str().is_none());
  has_parent || message_without_content || non_string_content
}
