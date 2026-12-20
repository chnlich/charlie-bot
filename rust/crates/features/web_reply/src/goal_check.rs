//! The `goal` turn-end check: a full manager turn that ends with no Goal stored asks once for it.
//!
//! The instruction snapshot's own Goal line tells a manager with no stored Goal to store it in that turn. This check
//! is the backstop: when the turn ends and the latest stored status still holds no Goal, the first miss blocks with
//! the reminder, so the same conversation continues and the manager can store the Goal before the turn ends. A miss
//! after that block in the same turn passes quietly, and the next turn asks again. A turn the colleague gate limited
//! to reading, a session whose status checks are off, and a turn the web checks do not judge pass without asking.

use charliebot_services::turn::{CheckResult, TurnInput};
use serde_json::Value;

use crate::audit::{blocked_before, web_turn_checks_apply};
use crate::status_record::GOAL_FIELD;

/// The check's name in the turn-end check list.
pub const GOAL_ENTRY: &str = "goal";

/// The reason of a turn's first miss: the Goal is unset, and the set that stores it, with the Goal's form.
fn block_reason() -> String {
  format!(
    "Session Goal reminder: the session stores no Goal. Run `charliebot web status set` with `{GOAL_FIELD}` set to \
     one line of at most {} characters with no Markdown heading, naming the result and the completion condition.",
    charliebot_store::task_goal::GOAL_MAX_CHARS,
  )
}

/// Answers the check for one turn of a turn-end run.
pub fn check_goal(input: &TurnInput) -> CheckResult {
  if input.colleague_read_only || !input.status_checks || !web_turn_checks_apply(input) {
    return CheckResult::Pass;
  }
  if input
    .status
    .get(GOAL_FIELD)
    .and_then(Value::as_str)
    .is_some_and(|goal| !goal.trim().is_empty())
  {
    return CheckResult::Pass;
  }
  if blocked_before(&input.turn, GOAL_ENTRY) {
    return CheckResult::Pass;
  }
  CheckResult::Block(block_reason())
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types::TURN_HOOKS;
  use charliebot_services::turn::TurnInput;
  use serde_json::json;

  use super::*;

  /// A turn input whose stored status payload is `status` and whose turn events are `turn`.
  fn input(status: Value, turn: Vec<Value>) -> TurnInput {
    TurnInput {
      session_id: "synthetic".to_string(),
      run_id: "synthetic-run".to_string(),
      colleague_read_only: false,
      parent_approved: false,
      exit_code: 0,
      continuation_failed: false,
      status,
      status_checked_at: None,
      status_checks: true,
      last_input_provenance: None,
      turn,
    }
  }

  /// A `turn_hooks` record of this turn that blocked on the `goal` entry.
  fn goal_block() -> Value {
    json!({"type": TURN_HOOKS, "results": [{"name": GOAL_ENTRY, "result": "block", "reason": "r"}]})
  }

  #[test]
  fn a_turn_with_a_stored_goal_passes() {
    let status = json!({"goal": "Ship the release.", "waiting": []});
    assert_eq!(check_goal(&input(status, Vec::new())), CheckResult::Pass);
  }

  #[test]
  fn a_turn_with_no_status_or_no_goal_blocks_once() {
    for status in [Value::Null, json!({"now": "building"}), json!({"goal": "  "})] {
      let turn = input(status, Vec::new());
      assert!(matches!(check_goal(&turn), CheckResult::Block(_)), "{turn:?}");
    }
  }

  #[test]
  fn a_second_miss_in_the_same_turn_passes_quietly() {
    let status = json!({"now": "building"});
    let turn = input(status, vec![goal_block()]);
    assert_eq!(check_goal(&turn), CheckResult::Pass);
  }

  #[test]
  fn a_read_only_or_unchecked_turn_is_not_asked() {
    let status = Value::Null;
    let mut read_only = input(status.clone(), Vec::new());
    read_only.colleague_read_only = true;
    assert_eq!(check_goal(&read_only), CheckResult::Pass);

    let mut unchecked = input(status, Vec::new());
    unchecked.status_checks = false;
    assert_eq!(check_goal(&unchecked), CheckResult::Pass);
  }

  #[test]
  fn an_unjudged_turn_is_not_asked() {
    let mut errored = input(Value::Null, Vec::new());
    errored.exit_code = 1;
    assert_eq!(check_goal(&errored), CheckResult::Pass);

    let close = input(Value::Null, vec![json!({"type": "task_close_requested"})]);
    assert_eq!(check_goal(&close), CheckResult::Pass);
  }
}
