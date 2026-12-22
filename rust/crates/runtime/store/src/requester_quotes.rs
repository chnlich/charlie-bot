//! The one owner of requester-quote matching: the event kinds a quote names, the chat events of a session, and the
//! check that a quote appears in an event of its kind. `charliebot delegate` checks a task spec's Requester Words with
//! it, and `charliebot artifact check` checks a page's opening words with it.

use std::path::Path;

use anyhow::anyhow;
use charliebot_core::config;
use charliebot_core::event_types;
use charliebot_core::str_methods;
use serde_json::Value;

use crate::chat_events::{self, LineRule};

/// The event kinds a requester quote names. Each kind matches the chat-log events it stands for: a user message is a
/// `user` event with string content; an agent message is an `agent_message` event; a scheduled-task prompt is a
/// `scheduled_trigger` event; a Slack or Discord thread message is the `agent_message` event that carries the
/// platform's summon block (`event_types::is_platform_summon`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequesterKind {
  User,
  Agent,
  Scheduled,
  Thread,
}

impl RequesterKind {
  pub fn parse(name: &str) -> Option<Self> {
    match name {
      "user" => Some(Self::User),
      "agent" => Some(Self::Agent),
      "scheduled" => Some(Self::Scheduled),
      "thread" => Some(Self::Thread),
      _ => None,
    }
  }

  pub fn name(self) -> &'static str {
    match self {
      Self::User => "user",
      Self::Agent => "agent",
      Self::Scheduled => "scheduled",
      Self::Thread => "thread",
    }
  }

  pub fn matches(self, event: &Value) -> bool {
    match self {
      Self::User => event_types::is_real_user_message(event),
      Self::Agent => event.get("type").and_then(Value::as_str) == Some(event_types::AGENT_MESSAGE),
      Self::Scheduled => {
        event.get("type").and_then(Value::as_str) == Some(event_types::SCHEDULED_TRIGGER)
      }
      Self::Thread => event_types::is_platform_summon(event),
    }
  }
}

/// Split a requester source `「quote」 (session <id>, <kind>)` at its last ` (session ` tag, so a quote may itself hold a
/// 」. Returns the quote, the session id and the kind name.
pub fn parse_requester_quote(text: &str) -> Option<(&str, &str, &str)> {
  let body = text.strip_prefix('「')?;
  let (quote, tail) = body.rsplit_once("」 (session ")?;
  let (session_id, kind) = tail.strip_suffix(')')?.split_once(", ")?;
  Some((quote, session_id, kind))
}

/// The events of a session's chat log, its archives and its live log in reading order, or `None` when the session has
/// no chat log under `home`.
pub fn session_chat_events(home: &Path, session_id: &str) -> anyhow::Result<Option<Vec<Value>>> {
  let session_dir = config::sessions_dir_in(home).join(session_id);
  let paths = chat_events::session_log_paths(&session_dir)
    .map_err(|error| anyhow!("reading the chat log of session {session_id}: {error}"))?;
  if paths.is_empty() {
    return Ok(None);
  }
  let mut events = Vec::new();
  for path in paths {
    let lines = chat_events::read_chat_lines(&path, LineRule::PerLine)
      .map_err(|error| anyhow!("reading {}: {error}", path.display()))?;
    for line in lines {
      let line = line.map_err(|error| anyhow!("{error}"))?;
      let event = line.decode().map_err(|error| {
        anyhow!("{}: line {}: not a JSON event: {error}", path.display(), line.number)
      })?;
      if !event.is_object() {
        return Err(anyhow!("{}: line {}: not a JSON object", path.display(), line.number));
      }
      events.push(event);
    }
  }
  Ok(Some(events))
}

/// Whether an event of `kind` in `events` holds `quote`. Both sides collapse their whitespace runs first, so a quote
/// that a page wraps across lines matches the message text it copies.
pub fn quote_in_events(events: &[Value], kind: RequesterKind, quote: &str) -> bool {
  let wanted = str_methods::collapse_whitespace(quote);
  events.iter().any(|event| {
    kind.matches(event)
      && event
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|content| str_methods::collapse_whitespace(content).contains(&wanted))
  })
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn a_quote_matches_a_user_event_after_whitespace_collapses_on_both_sides() {
    let events = [json!({"type": "user", "content": "keep  the\nrouting   simple"})];
    assert!(quote_in_events(&events, RequesterKind::User, "keep the routing simple"));
    assert!(quote_in_events(&events, RequesterKind::User, "  keep the routing\tsimple "));
  }

  #[test]
  fn a_quote_that_differs_by_one_character_does_not_match() {
    let events = [json!({"type": "user", "content": "keep the routing simple"})];
    assert!(!quote_in_events(&events, RequesterKind::User, "keep the routing simply"));
  }

  #[test]
  fn a_quote_matches_only_an_event_of_its_kind() {
    let events = [json!({"type": "agent_message", "content": "keep the routing simple"})];
    assert!(!quote_in_events(&events, RequesterKind::User, "keep the routing simple"));
    assert!(quote_in_events(&events, RequesterKind::Agent, "keep the routing simple"));
  }

  #[test]
  fn a_kind_name_parses_to_its_kind_and_back() {
    for kind in
      [RequesterKind::User, RequesterKind::Agent, RequesterKind::Scheduled, RequesterKind::Thread]
    {
      assert_eq!(RequesterKind::parse(kind.name()), Some(kind));
    }
    assert_eq!(RequesterKind::parse("assistant"), None);
  }
}
