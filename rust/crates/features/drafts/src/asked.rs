//! A draft that the operator asked for in the chat of its session: which message counts as the operator's own, the
//! messages around it for the cold read, and the refusal to send one body to one place twice.

use charliebot_agents::one_shot::assistant_text;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::draft::RegisteredDraft;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_USER, SOURCE_SESSION_ID_FIELD};
use serde::Serialize;
use serde_json::Value;

use crate::error::DraftError;
use crate::log;

/// The messages the cold read gets on each side of the named one.
const AROUND: usize = 4;
/// The most characters of one surrounding message. The named message is whole.
const AROUND_CHARS: usize = 4000;
/// The mark of a text that an agent wrote and the operator reviewed, so its words are not the operator's own.
const REVIEWED_MARK: &str = "[AI reply, reviewed by";
/// The `input_mode` of speech.
const TALK_MODE: &str = "talk";

/// One message of the conversation around the named one.
#[derive(Debug, Serialize)]
pub struct Message {
  /// `operator`, `session` (what this session wrote), `draft card` or `someone else`.
  pub from: &'static str,
  pub text: String,
  /// Whether this is the message the draft names.
  pub named: bool,
}

/// The operator's words in `event`, or `None` when the event is not the operator's own message in `session_id`. A
/// message counts when it was typed on the web page, or is a chat message whose sender the server recorded as the
/// operator (`event_types::operator_message_text`). A copy from another session and speech do not count.
fn operator_words<'a>(event: &'a Value, session_id: &str) -> Option<&'a str> {
  let field = |name: &str| event.get(name).and_then(Value::as_str);
  if field(SOURCE_SESSION_ID_FIELD) != Some(session_id)
    || field(event_types::INPUT_MODE) == Some(TALK_MODE)
    || (field("type") == Some(event_types::USER) && field(ACTOR_FIELD) != Some(ACTOR_USER))
  {
    return None;
  }
  event_types::operator_message_text(event)
    .filter(|text| !text.trim_start().starts_with(REVIEWED_MARK))
}

fn events(features: &FeatureContext, session_id: &str) -> Result<Vec<Value>, DraftError> {
  let events = features
    .store
    .load_chat_events_sync(session_id)
    .map_err(|error| DraftError::Internal(error.to_string()))?;
  Ok(events.iter().map(|event| event.to_value()).collect())
}

fn refusal(session_id: &str, event: u64) -> DraftError {
  DraftError::NotPermitted(format!(
    "event {event} is not a message of the operator in session {session_id}: name one that the operator typed on \
     the web page or posted in a chat place"
  ))
}

/// Refuses an `event` that is not the operator's own message in `session_id`.
pub fn operator_message(
  features: &FeatureContext,
  session_id: &str,
  event: u64,
) -> Result<(), DraftError> {
  conversation(features, session_id, event).map(|_| ())
}

/// The named message of the operator and up to [`AROUND`] messages on each side of it, in log order. `event` is the
/// message's global event index.
pub fn conversation(
  features: &FeatureContext,
  session_id: &str,
  event: u64,
) -> Result<Vec<Message>, DraftError> {
  let start = usize::try_from(event).map_err(|_| refusal(session_id, event))?;
  let (found, _) = features
    .store
    .load_chat_events_range(session_id, start, start.saturating_add(1))
    .map_err(|error| DraftError::Internal(error.to_string()))?;
  let Some(id) = found.first().map(|found| found.to_value()["id"].clone()).filter(Value::is_string)
  else {
    return Err(refusal(session_id, event));
  };
  conversation_of(&events(features, session_id)?, session_id, &id)
    .ok_or_else(|| refusal(session_id, event))
}

fn conversation_of(events: &[Value], session_id: &str, id: &Value) -> Option<Vec<Message>> {
  let mut messages = Vec::new();
  let mut named = None;
  for event in events {
    if event.get("id") == Some(id) {
      let text = operator_words(event, session_id)?.to_string();
      named = Some(messages.len());
      messages.push(Message { from: "operator", text, named: true });
      continue;
    }
    let content = || event.get("content").and_then(Value::as_str).unwrap_or_default().to_string();
    let (from, text) = match event.get("type").and_then(Value::as_str) {
      Some(event_types::USER | event_types::AGENT_MESSAGE) => {
        match operator_words(event, session_id) {
          Some(words) => ("operator", words.to_string()),
          None => ("someone else", content()),
        }
      }
      Some(event_types::ASSISTANT) => ("session", assistant_text(event)),
      Some(event_types::DRAFT_REGISTERED) => ("draft card", log_text(event, log::BODY).to_string()),
      _ => continue,
    };
    if !text.trim().is_empty() {
      messages.push(Message {
        from,
        text: text.chars().take(AROUND_CHARS).collect(),
        named: false,
      });
    }
  }
  let named = named?;
  messages.truncate(named + AROUND + 1);
  Some(messages.split_off(named.saturating_sub(AROUND)))
}

fn log_text<'a>(event: &'a Value, field: &str) -> &'a str {
  event.get(field).and_then(Value::as_str).unwrap_or_default()
}

// Slack opens the same group conversation in any recipient order.
fn destination(target: &Value) -> Value {
  let mut place = target.clone();
  if let Some(users) = place.get_mut("users").and_then(Value::as_array_mut) {
    users.sort_unstable_by(|a, b| a.as_str().cmp(&b.as_str()));
  }
  place
}

/// The lock key of one body to one place.
pub fn place_key(draft: &RegisteredDraft) -> String {
  format!("{}:{}:{}", draft.platform, destination(&draft.target), draft.sha256)
}

/// Why `draft` must not go out again: a draft of the same body to the same place was sent, or may have been.
pub fn sent_before(
  features: &FeatureContext,
  session_id: &str,
  draft: &RegisteredDraft,
) -> Result<Option<String>, DraftError> {
  let events = events(features, session_id)?;
  let place = destination(&draft.target);
  let same: Vec<&str> = events
    .iter()
    .filter(|event| {
      log_text(event, "type") == event_types::DRAFT_REGISTERED
        && log_text(event, log::PLATFORM) == draft.platform
        && destination(&event[log::TARGET]) == place
        && log_text(event, log::SHA256) == draft.sha256
    })
    .map(|event| log_text(event, log::DRAFT_ID))
    .collect();
  let out = events.iter().any(|event| {
    same.contains(&log_text(event, log::DRAFT_ID))
      && match log_text(event, "type") {
        event_types::DRAFT_SENT => true,
        event_types::DRAFT_FAILED => log_text(event, log::OUTCOME) == "unknown",
        _ => false,
      }
  });
  Ok(out.then(|| "the same text was already sent to this place, or may have been".to_string()))
}
