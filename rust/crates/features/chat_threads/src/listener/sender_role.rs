//! The sender role of a listened message: the operator's, another person's, or a bot's. The server classifies each
//! arriving message's sender when it lands, and the role lands on the message's platform block under `sender_role`. The
//! turn's input line shows it (`role_line`), so a turn reads the role the server decided.

use serde_json::Value;

/// The key of a message's platform block that names the sender's role as the server decided it.
pub const SENDER_ROLE: &str = "sender_role";

/// The role of a message's sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SenderRole {
  /// The operator: a sender the platform config lists as an operator.
  Operator,
  /// Another person: a sender that is not the operator, or a message with no sender.
  Other,
  /// A bot's post.
  Bot,
}

impl SenderRole {
  /// The role of a sender: a bot when `bot`, else the operator when `operator`, else another person.
  pub fn of(bot: bool, operator: bool) -> Self {
    if bot {
      Self::Bot
    } else if operator {
      Self::Operator
    } else {
      Self::Other
    }
  }

  /// The value the platform block stores.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Operator => "operator",
      Self::Other => "other",
      Self::Bot => "bot",
    }
  }
}

/// The line that states a message input's sender role to the turn, or None when the input's `platform` block names none.
pub fn role_line(input_event: &Value, platform: &str) -> Option<String> {
  let role = input_event.get(platform)?.get(SENDER_ROLE)?.as_str()?;
  Some(format!("[Sender role: {role}]"))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn the_sender_classifies_as_a_bot_the_operator_or_another_person() {
    assert_eq!(SenderRole::of(true, false), SenderRole::Bot);
    assert_eq!(
      SenderRole::of(true, true),
      SenderRole::Bot,
      "a bot's marker decides before the operator's sender"
    );
    assert_eq!(SenderRole::of(false, true), SenderRole::Operator);
    assert_eq!(SenderRole::of(false, false), SenderRole::Other);
  }

  #[test]
  fn the_turn_line_names_the_stored_role_of_the_platform_block_only() {
    let message = json!({"slack": {"mention_ts": "1.0", "sender_role": "other"}});
    assert_eq!(role_line(&message, "slack").as_deref(), Some("[Sender role: other]"));
    assert_eq!(role_line(&message, "discord"), None, "another platform's block names no role");
    let plain = json!({"slack": {"channel_id": "C1"}});
    assert_eq!(role_line(&plain, "slack"), None, "a block without a role states none");
  }
}
