//! The age rule of the turn-end status checks: a turn owes a status command only when the session's status is a day
//! old.
//!
//! The age runs from the newest `web status set` or `web status confirm` recorded before the turn began
//! (`TurnInput::status_checked_at`) to the moment the check runs. Both commands record an event, so each one starts a
//! new day. A session that stores no status, or recorded no command before the turn, owes the command on every turn.

use charliebot_registry::turn::TurnInput;
use charliebot_store::metadata::UtcDateTime;
use time::Duration;

/// The age at which a stored status owes a set or confirm again.
pub const STATUS_COMMAND_INTERVAL: Duration = Duration::hours(24);

/// Whether the turn owes a status command at `now`: the session stores no status, no set or confirm was recorded
/// before the turn, or the newest one is `STATUS_COMMAND_INTERVAL` old or older. A time that does not parse reads as
/// no time.
pub fn status_command_due(input: &TurnInput, now: UtcDateTime) -> bool {
  if input.status.is_null() {
    return true;
  }
  let checked_at = input.status_checked_at.as_deref().and_then(|text| UtcDateTime::parse(text).ok());
  checked_at.is_none_or(|at| now.into_inner() - at.into_inner() >= STATUS_COMMAND_INTERVAL)
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use super::*;

  fn input(status: Value, status_checked_at: Option<&str>) -> TurnInput {
    TurnInput {
      session_id: "web-session".to_string(),
      colleague_read_only: false,
      parent_approved: false,
      exit_code: 0,
      continuation_failed: false,
      status,
      status_checked_at: status_checked_at.map(str::to_string),
      last_input_provenance: None,
      turn: Vec::new(),
    }
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  #[test]
  fn the_command_is_due_from_exactly_one_day_on() {
    let now = at("2026-03-02T12:00:00Z");
    let stored = json!({"goal": "g", "waiting": []});
    for (checked_at, due) in [
      ("2026-03-02T11:59:59Z", false),
      ("2026-03-01T12:00:00.000001Z", false),
      ("2026-03-01T12:00:00Z", true),
      ("2026-03-01T11:59:59Z", true),
      ("2026-01-01T00:00:00Z", true),
      // The store stamps an event with a `+00:00` offset.
      ("2026-03-02T11:00:00.123400+00:00", false),
      ("2026-03-01T12:00:00+00:00", true),
    ] {
      assert_eq!(status_command_due(&input(stored.clone(), Some(checked_at)), now), due, "{checked_at}");
    }
  }

  #[test]
  fn a_status_never_set_or_never_timed_owes_the_command() {
    let now = at("2026-03-02T12:00:00Z");
    let stored = json!({"goal": "g", "waiting": []});
    assert!(status_command_due(&input(Value::Null, None), now));
    // A confirm of a session that stores no status starts no day.
    assert!(status_command_due(&input(Value::Null, Some("2026-03-02T11:59:59Z")), now));
    assert!(status_command_due(&input(stored.clone(), None), now));
    assert!(status_command_due(&input(stored, Some("not a time")), now));
  }
}
