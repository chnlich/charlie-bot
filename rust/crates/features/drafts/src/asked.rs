//! A draft that the operator asked for in the chat of its session: which message counts as the operator's own, the
//! messages around it for the cold read, and the refusal to send one body to one place twice.

use charliebot_agents::one_shot::assistant_text;
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::draft::RegisteredDraft;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_USER, SOURCE_SESSION_ID_FIELD};
use serde_json::Value;

use crate::asked_message::{MESSAGE_CHARS, Message};
use crate::asked_seen;
use crate::error::DraftError;
use crate::log;

/// The messages the cold read gets on each side of the named one.
const AROUND: usize = 4;
/// The mark of a text that an agent wrote and the operator reviewed, so its words are not the operator's own.
const REVIEWED_MARK: &str = "[AI reply, reviewed by";
/// The `input_mode` of speech.
const TALK_MODE: &str = "talk";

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
  let (events, named) = named_event(features, session_id, event)?;
  operator_words(&events[named], session_id).map(|_| ()).ok_or_else(|| refusal(session_id, event))
}

/// The named message of the operator and up to [`AROUND`] messages on each side of it, in log order. Directly before
/// the named message stands what the operator was looking at (`asked_seen`). `event` is the message's global event
/// index, and `replaces` the id of the card that the new draft replaces.
pub async fn conversation(
  features: &FeatureContext,
  session_id: &str,
  event: u64,
  replaces: Option<&str>,
) -> Result<Vec<Message>, DraftError> {
  let (events, named) = named_event(features, session_id, event)?;
  let (mut messages, at) =
    conversation_of(&events, session_id, named).ok_or_else(|| refusal(session_id, event))?;
  let words = &messages[at].text;
  let seen =
    asked_seen::messages(&events[..named], &events[named], words, session_id, replaces).await;
  messages.splice(at..at, seen);
  Ok(messages)
}

/// The session's events and the place in them of the event with the global index `event`.
fn named_event(
  features: &FeatureContext,
  session_id: &str,
  event: u64,
) -> Result<(Vec<Value>, usize), DraftError> {
  let start = usize::try_from(event).map_err(|_| refusal(session_id, event))?;
  let (found, _) = features
    .store
    .load_chat_events_range(session_id, start, start.saturating_add(1))
    .map_err(|error| DraftError::Internal(error.to_string()))?;
  let Some(id) = found.first().map(|found| found.to_value()["id"].clone()).filter(Value::is_string)
  else {
    return Err(refusal(session_id, event));
  };
  let events = events(features, session_id)?;
  let named = events.iter().position(|event| event.get("id") == Some(&id));
  named.map(|named| (events, named)).ok_or_else(|| refusal(session_id, event))
}

/// The messages around the event at `named`, and the place of its own message in them. `None` when that event is not
/// the operator's own message.
fn conversation_of(
  events: &[Value],
  session_id: &str,
  named: usize,
) -> Option<(Vec<Message>, usize)> {
  let mut messages = Vec::new();
  let mut at = 0;
  for (index, event) in events.iter().enumerate() {
    if index == named {
      let text = operator_words(event, session_id)?.to_string();
      at = messages.len();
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
      Some(
        event_types::WEB_REPLY
        | event_types::SLACK_REPLY
        | event_types::DISCORD_REPLY
        | event_types::FEISHU_REPLY,
      ) => ("session", content()),
      Some(event_types::DRAFT_REGISTERED) => {
        ("draft card", log::value_text(event, log::BODY).to_string())
      }
      _ => continue,
    };
    if !text.trim().is_empty() {
      messages.push(Message::other(from, &text, MESSAGE_CHARS));
    }
  }
  messages.truncate(at + AROUND + 1);
  let first = at.saturating_sub(AROUND);
  Some((messages.split_off(first), at - first))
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
      log::value_text(event, "type") == event_types::DRAFT_REGISTERED
        && log::value_text(event, log::PLATFORM) == draft.platform
        && destination(&event[log::TARGET]) == place
        && log::value_text(event, log::SHA256) == draft.sha256
    })
    .map(|event| log::value_text(event, log::DRAFT_ID))
    .collect();
  let out = events.iter().any(|event| {
    same.contains(&log::value_text(event, log::DRAFT_ID))
      && match log::value_text(event, "type") {
        event_types::DRAFT_SENT => true,
        event_types::DRAFT_FAILED => log::value_text(event, log::OUTCOME) == "unknown",
        _ => false,
      }
  });
  Ok(out.then(|| "the same text was already sent to this place, or may have been".to_string()))
}
