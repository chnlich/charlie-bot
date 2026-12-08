//! The quote lines of a task spec's `## Requester Words` section, and the event kind that each quote names.

use charliebot_core::event_types;
use serde_json::Value;

/// The event kinds a requester quote names. Each kind matches the chat-log events it stands for: a user message is a
/// `user` event with string content; an agent message is an `agent_message` event; a scheduled-task prompt is a
/// `scheduled_trigger` event; a Slack or Discord thread message is the `agent_message` event that carries the
/// platform's summon block (`event_types::is_platform_summon`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RequesterKind {
  User,
  Agent,
  Scheduled,
  Thread,
}

impl RequesterKind {
  pub(super) fn parse(name: &str) -> Option<Self> {
    match name {
      "user" => Some(Self::User),
      "agent" => Some(Self::Agent),
      "scheduled" => Some(Self::Scheduled),
      "thread" => Some(Self::Thread),
      _ => None,
    }
  }

  pub(super) fn name(self) -> &'static str {
    match self {
      Self::User => "user",
      Self::Agent => "agent",
      Self::Scheduled => "scheduled",
      Self::Thread => "thread",
    }
  }

  pub(super) fn matches(self, event: &Value) -> bool {
    match self {
      Self::User => event_types::is_real_user_message(event),
      Self::Agent => event.get("type").and_then(Value::as_str) == Some(event_types::AGENT_MESSAGE),
      Self::Scheduled => event.get("type").and_then(Value::as_str) == Some(event_types::SCHEDULED_TRIGGER),
      Self::Thread => event_types::is_platform_summon(event),
    }
  }
}

/// Split a quote line at its last ` (session ` tag, so a quote may itself hold a 」.
pub(super) fn parse_requester_line(line: &str) -> Option<(&str, &str, &str)> {
  let body = line.strip_prefix("- 「")?;
  let (quote, tail) = body.rsplit_once("」 (session ")?;
  let (session_id, kind) = tail.strip_suffix(')')?.split_once(", ")?;
  Some((quote, session_id, kind))
}
