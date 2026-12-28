//! The turn-end checks on an input that waited for the turn: written while the previous turn ran, it stands before that
//! turn's `master_done` in the log.

use charliebot_core::event_types::CHILD_REPORT;
use charliebot_tasks::session_turn;

use super::*;
use crate::test_support::Home;

fn input_of(session: &str, turn: Vec<Value>) -> TurnInput {
  TurnInput {
    session_id: session.to_string(),
    run_id: "run-2".to_string(),
    colleague_read_only: false,
    parent_approved: false,
    exit_code: 0,
    continuation_failed: false,
    status: Value::Null,
    status_checked_at: None,
    status_checks: true,
    last_input_provenance: None,
    turn,
  }
}

fn reply_at(id: &str, timestamp: &str) -> Value {
  json!({"type": WEB_REPLY, "id": id, "content": "answer", "timestamp": timestamp})
}

fn block_record(name: &str) -> Value {
  json!({"type": TURN_HOOKS, "id": "record-1", "results": [{"name": name, "result": "block", "reason": "r"}]})
}

fn at(second: u32) -> String {
  format!("2026-01-01T00:00:{second:02}Z")
}

fn stored(kind: &str, id: &str, second: u32) -> Value {
  json!({"type": kind, "id": id, "content": id, "timestamp": at(second)})
}

async fn append_all(home: &Home, session: &str, events: Vec<Value>) {
  for event in events {
    home.features.store.append_chat_event(session, event).await.unwrap();
  }
}

/// The running manager run of `session`, started at `second`, whose record names `inputs`.
fn running_run(home: &Home, session: &str, second: u32, inputs: &[&str]) {
  let record = json!({"id": "run-2", "session_id": session, "kind": "manager_turn",
    "input_event_ids": inputs, "started_at": at(second)});
  let path = home.features.store.run_metadata_path(session, "run-2");
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, record.to_string()).unwrap();
}

/// A session in which `waited` was written while the previous turn ran, which posted a web reply after it and ended.
async fn waited_session(home: &Home, name: &str, waited: Value) -> String {
  let session = home.manager(name, None).await;
  let events = vec![
    stored("user", "earlier-a", 1),
    waited,
    reply_at("r1", &at(3)),
    stored("master_done", "done-1", 4),
  ];
  append_all(home, &session, events).await;
  session
}

async fn web_reply_of(home: &Home, session: &str) -> CheckResult {
  let turn = session_turn::current_turn(&home.features, session).unwrap();
  check_web_reply(&home.features, &input_of(session, turn)).await.unwrap()
}

#[tokio::test]
async fn a_message_that_waited_for_the_turn_needs_its_own_web_reply() {
  let home = Home::new();
  let session = waited_session(&home, "waited", stored("user", "waited-b", 2)).await;
  running_run(&home, &session, 5, &["waited-b"]);
  append_all(&home, &session, vec![stored("assistant", "a2", 6)]).await;

  let CheckResult::Block(reason) = web_reply_of(&home, &session).await else {
    panic!("the reply of the previous turn does not answer the waited message")
  };
  assert!(reason.contains("waited-b") && !reason.contains("earlier-a"), "{reason}");

  append_all(&home, &session, vec![block_record(WEB_REPLY_ENTRY)]).await;
  let second = web_reply_of(&home, &session).await;
  assert_eq!(second, CheckResult::Notice(reply::NOTICE_TEXT.to_string()));
  let turn = session_turn::current_turn(&home.features, &session).unwrap();
  assert!(show_notice(&home.features, &session, &turn, reply::NOTICE_TEXT).await.unwrap());

  append_all(&home, &session, vec![reply_at("r2", &at(8))]).await;
  assert_eq!(web_reply_of(&home, &session).await, CheckResult::Pass);
}

#[tokio::test]
async fn each_input_needs_a_reply_after_its_own_receipt() {
  let home = Home::new();
  let session = waited_session(&home, "two-inputs", stored("user", "waited-b", 2)).await;
  running_run(&home, &session, 5, &["waited-b", "in-turn-c", "not-in-the-log"]);
  let delivered = json!({"type": "input_delivered", "id": "delivered-c", "input_event_id": "in-turn-c",
    "run_id": "run-2", "timestamp": at(8)});
  let events = vec![stored("user", "in-turn-c", 6), reply_at("r2", &at(7)), delivered];
  append_all(&home, &session, events).await;

  let turn = session_turn::current_turn(&home.features, &session).unwrap();
  let received: Vec<(&str, &str)> = turn
    .iter()
    .filter_map(|event| Some((event["id"].as_str()?, event[RECEIVED_AT_FIELD].as_str()?)))
    .collect();
  assert_eq!(turn[0]["id"], "waited-b");
  assert_eq!(turn.iter().filter(|event| event["id"] == "waited-b").count(), 1);
  assert_eq!(received.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ["waited-b", "in-turn-c"]);
  let open = unanswered_user_messages(&turn).unwrap();
  assert_eq!(open.iter().map(|(id, ..)| id.as_str()).collect::<Vec<_>>(), ["in-turn-c"]);
}

#[tokio::test]
async fn a_child_report_that_waited_is_seen_by_status_reread() {
  let home = Home::new();
  let report = json!({"type": CHILD_REPORT, "id": "report", "summary": "done", "timestamp": at(2),
    "child_session_id": "child"});
  let session = waited_session(&home, "waited-report", report).await;
  running_run(&home, &session, 5, &["report"]);

  let turn = session_turn::current_turn(&home.features, &session).unwrap();
  let input = TurnInput { status: json!({"remaining": ["ship it"]}), ..input_of(&session, turn) };
  assert!(matches!(
    check_status_reread(&input, UtcDateTime::parse(&at(9)).unwrap()),
    CheckResult::Block(_)
  ));
}

#[tokio::test]
async fn waited_inputs_follow_history_order_even_when_claimed_in_reverse() {
  let home = Home::new();
  let session = home.manager("reverse", None).await;
  let events = vec![stored("user", "b", 1), stored("user", "c", 2), stored("master_done", "d", 3)];
  append_all(&home, &session, events).await;
  running_run(&home, &session, 4, &["c", "b"]);
  let turn = session_turn::current_turn(&home.features, &session).unwrap();
  assert_eq!(turn[0]["content"], "b");
  assert_eq!(turn[1]["content"], "c");
}
