//! The two status checks under the age rule: a turn owes a status command only when the newest set or confirm before
//! it is a day old, and either command starts a new day.

use charliebot_services::turn::{CheckResult, TurnInput};
use charliebot_store::metadata::UtcDateTime;
use charliebot_web_reply::audit::{
  STATUS_REREAD_ENTRY, WEB_STATUS_ENTRY, check_status_reread, check_web_status,
};
use serde_json::{Value, json};

/// The moment each check runs: the end of the turn.
const NOW: &str = "2026-03-02T12:00:00Z";
/// A status command recorded one hour before `NOW`.
const FRESH: &str = "2026-03-02T11:00:00Z";
/// A status command recorded exactly 24 hours before `NOW`.
const ONE_DAY: &str = "2026-03-01T12:00:00Z";
/// A status command recorded one second short of 24 hours before `NOW`.
const UNDER_ONE_DAY: &str = "2026-03-01T12:00:01Z";

fn now() -> UtcDateTime {
  UtcDateTime::parse(NOW).unwrap()
}

/// A stored status whose Waiting on you and Remaining lists both hold an item.
fn stored() -> Value {
  json!({"goal": "g", "now": "n", "waiting": [{"text": "Choose the title", "context": "c"}], "remaining": ["Land it"]})
}

/// A user message the turn received.
fn user() -> Value {
  json!({"type": "user", "id": "u1", "content": "the question", "received_at": "2026-03-02T11:30:00Z"})
}

fn set(changed: &[&str]) -> Value {
  json!({"type": "web_status", "id": "s1", "web_status_changed": changed})
}

fn confirm() -> Value {
  json!({"type": "web_status_confirmed", "id": "c1"})
}

fn block_record(name: &str) -> Value {
  json!({"type": "turn_hooks", "id": "r1", "results": [{"name": name, "result": "block", "reason": "r"}]})
}

/// The input of a turn that holds `turn`, in a session whose newest status command before the turn is at
/// `status_checked_at`.
fn input(status: Value, status_checked_at: Option<&str>, turn: Vec<Value>) -> TurnInput {
  TurnInput {
    session_id: "web-session".to_string(),
    run_id: "synthetic-run".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code: 0,
    continuation_failed: false,
    status,
    status_checked_at: status_checked_at.map(str::to_string),
    status_checks: true,
    last_input_provenance: None,
    turn,
  }
}

#[test]
fn a_fresh_status_passes_both_checks_without_a_status_command() {
  // The turn received an input, both lists hold items, and it ran no status command: every reminder case of old.
  for turn in [
    vec![user()],
    vec![],
    vec![user(), block_record(WEB_STATUS_ENTRY), block_record(STATUS_REREAD_ENTRY)],
  ] {
    for checked_at in [FRESH, UNDER_ONE_DAY] {
      let input = input(stored(), Some(checked_at), turn.clone());
      assert_eq!(check_web_status(&input, now()), CheckResult::Pass, "{checked_at}");
      assert_eq!(check_status_reread(&input, now()), CheckResult::Pass, "{checked_at}");
    }
  }
  // A failed continuation of a fresh status shows no status notice either.
  let failed = TurnInput {
    exit_code: 1,
    continuation_failed: true,
    ..input(stored(), Some(FRESH), vec![user()])
  };
  assert_eq!(check_web_status(&failed, now()), CheckResult::Pass);
  assert_eq!(check_status_reread(&failed, now()), CheckResult::Pass);
}

#[test]
fn a_status_one_day_old_blocks_both_checks_as_before() {
  for checked_at in [ONE_DAY, "2026-02-01T00:00:00Z"] {
    let bare = input(stored(), Some(checked_at), vec![user()]);
    let CheckResult::Block(reason) = check_web_status(&bare, now()) else {
      panic!("web-status blocks: {checked_at}")
    };
    assert!(
      reason.contains("24 hours ago or longer") && reason.contains("web status confirm"),
      "{reason}"
    );
    let CheckResult::Block(reason) = check_status_reread(&bare, now()) else {
      panic!("status-reread blocks")
    };
    assert!(reason.contains("Waiting on you holds 1 item and Remaining holds 1 item"), "{reason}");

    // The second miss: web-status passes quietly, and status-reread notices the lists left.
    let again = vec![user(), block_record(WEB_STATUS_ENTRY), block_record(STATUS_REREAD_ENTRY)];
    let second = input(stored(), Some(checked_at), again);
    assert_eq!(check_web_status(&second, now()), CheckResult::Pass);
    assert!(matches!(check_status_reread(&second, now()), CheckResult::Notice(_)));
  }
}

#[test]
fn a_command_of_the_turn_satisfies_a_due_check_as_before() {
  // A confirm ends the turn for web-status, and does not store the lists for status-reread.
  let confirmed = input(stored(), Some(ONE_DAY), vec![user(), confirm()]);
  assert_eq!(check_web_status(&confirmed, now()), CheckResult::Pass);
  assert!(matches!(check_status_reread(&confirmed, now()), CheckResult::Block(_)));

  // A set after the input that names both lists satisfies both.
  let set_after = input(stored(), Some(ONE_DAY), vec![user(), set(&["waiting", "remaining"])]);
  assert_eq!(check_web_status(&set_after, now()), CheckResult::Pass);
  assert_eq!(check_status_reread(&set_after, now()), CheckResult::Pass);

  // A set before the input satisfies web-status only.
  let set_before = input(stored(), Some(ONE_DAY), vec![set(&["waiting", "remaining"]), user()]);
  assert_eq!(check_web_status(&set_before, now()), CheckResult::Pass);
  assert!(matches!(check_status_reread(&set_before, now()), CheckResult::Block(_)));
}

#[test]
fn a_status_never_set_owes_the_command_on_every_turn() {
  let never = input(Value::Null, None, vec![user()]);
  assert!(matches!(check_web_status(&never, now()), CheckResult::Block(_)));
  // A confirm with no stored status starts no day: the next turn still owes the command.
  let confirmed_only = input(Value::Null, Some(FRESH), vec![user()]);
  assert!(matches!(check_web_status(&confirmed_only, now()), CheckResult::Block(_)));
  // The first set of a session passes the turn that ran it.
  let first_set =
    input(stored(), None, vec![user(), set(&["goal", "now", "waiting", "remaining"])]);
  assert_eq!(check_web_status(&first_set, now()), CheckResult::Pass);
  assert_eq!(check_status_reread(&first_set, now()), CheckResult::Pass);
}
