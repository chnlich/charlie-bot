//! The sender role of a summons: the server's roster verdict at intake, carried to the turn.
//!
//! Each platform's intake judges an `@` against its roster and admits the operator and the colleagues it lists. The verdict
//! lands on the summons' platform block under `sender_role`, and the turn's input line shows it (`role_line`). A turn
//! reads the role the server decided, so it never judges the roster itself.

use serde_json::Value;

/// The key of a summons' platform block that names the sender's role as intake decided it.
pub const SENDER_ROLE: &str = "sender_role";

/// The role of a summons' sender as intake decided it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SenderRole {
  /// The operator: a sender the platform config lists as an operator.
  Operator,
  /// A sender the intake admits who is not the operator.
  Colleague,
  /// A sender the intake does not admit.
  Other,
}

impl SenderRole {
  /// The role of a sender: the operator when `operator`, a colleague when `admitted` otherwise, else other.
  pub fn of(operator: bool, admitted: bool) -> Self {
    if operator {
      Self::Operator
    } else if admitted {
      Self::Colleague
    } else {
      Self::Other
    }
  }

  /// The value the platform block stores.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Operator => "operator",
      Self::Colleague => "colleague",
      Self::Other => "other",
    }
  }

  /// Whether intake admits the sender: the operator or a colleague.
  pub fn admitted(self) -> bool {
    self != Self::Other
  }
}

/// The line that states a summons input's sender role to the turn, or None when the input's `platform` block names none.
pub fn role_line(input_event: &Value, platform: &str) -> Option<String> {
  let role = input_event.get(platform)?.get(SENDER_ROLE)?.as_str()?;
  Some(format!("[Sender role: {role}]"))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn intake_verdict_maps_to_the_operator_colleague_and_other_roles() {
    assert_eq!(SenderRole::of(true, true), SenderRole::Operator);
    assert_eq!(SenderRole::of(true, false), SenderRole::Operator);
    assert_eq!(SenderRole::of(false, true), SenderRole::Colleague);
    assert_eq!(SenderRole::of(false, false), SenderRole::Other);
    assert!(SenderRole::Colleague.admitted());
    assert!(!SenderRole::Other.admitted());
  }

  #[test]
  fn the_turn_line_names_the_stored_role_of_the_platform_block_only() {
    let summons = json!({"slack": {"mention_ts": "1.0", "sender_role": "colleague"}});
    assert_eq!(role_line(&summons, "slack").as_deref(), Some("[Sender role: colleague]"));
    assert_eq!(role_line(&summons, "discord"), None, "another platform's block names no role");
    let plain = json!({"slack": {"channel_id": "C1"}});
    assert_eq!(role_line(&plain, "slack"), None, "a block without a role states none");
  }
}
