use std::cell::RefCell;

use charliebot_cli_common::exit::CliExit;
use charliebot_tasks::page_read::COLD_READ_CHECK_PATH;
use serde_json::{Value, json};

use super::{FindingsRead, run_reply};

/// One submission whose check request answers `check` and whose reader, when it is asked, gives `read`: the command's
/// outcome and each request it sent.
fn submit(
  check: Value,
  read: Option<Result<FindingsRead, String>>,
) -> (Result<Value, CliExit>, Vec<(String, Value)>) {
  let requests = RefCell::new(Vec::new());
  let outcome = run_reply(
    "session",
    "5 tests failed.",
    ("check", json!({"request": "check"})),
    ("post", json!({"request": "post", "pictures": ["synthetic-picture-path"]})),
    |endpoint, body| {
      requests.borrow_mut().push((endpoint.to_string(), body));
      Ok(if endpoint == "check" { check.clone() } else { json!({"posted": true}) })
    },
    |text, record| {
      assert_eq!((text, record), ("5 tests failed.", "[time] tool: 3 tests failed"));
      read.expect("this submission must not start a reader")
    },
  );
  (outcome, requests.into_inner())
}

fn read_required() -> Value {
  json!({
    "read_required": true,
    "round": 1,
    "turn_text": "[time] tool: 3 tests failed",
    "target": "synthetic:thread",
  })
}

fn reading(findings: &[&str]) -> Option<Result<FindingsRead, String>> {
  let findings = findings.iter().map(|finding| finding.to_string()).collect();
  Some(Ok(FindingsRead {
    backend: "reader-stub".into(),
    answer: "(1) the answer".into(),
    findings,
  }))
}

#[test]
fn a_reply_posts_after_a_clean_read_or_without_a_read_that_the_check_does_not_ask_for() {
  let unread = json!({"read_required": false, "findings": ["held twice"], "target": "t"});
  for (check, read) in [(read_required(), reading(&[])), (unread, None)] {
    let (outcome, requests) = submit(check, read);
    assert_eq!(outcome.unwrap(), json!({"posted": true}));
    let sent = [
      ("check".to_string(), json!({"request": "check"})),
      ("post".to_string(), json!({"request": "post", "pictures": ["synthetic-picture-path"]})),
    ];
    assert_eq!(requests, sent);
  }
}

#[test]
fn a_repeated_request_answers_the_stored_receipt_and_posts_nothing() {
  let receipt = json!({"posted": true, "text": "synthetic reply"});
  let (outcome, requests) = submit(receipt.clone(), None);
  assert_eq!(outcome.unwrap(), receipt);
  assert_eq!(requests.len(), 1);
}

#[test]
fn a_finding_or_a_read_without_a_verdict_is_recorded_and_posts_nothing() {
  let held = json!({
    "backend": "reader-stub",
    "answer": "(1) the answer",
    "findings": ["5 tests failed. Record shows 3."],
  });
  let unanswered = json!({
    "backend": "none",
    "findings": ["An earlier cold read of this reply did not answer in time."],
  });
  for (read, code, error, recorded) in [
    (reading(&["5 tests failed. Record shows 3."]), 3, "thread reply held", held),
    (Some(Err("did not answer in time".to_string())), 1, "did not answer in time", unanswered),
  ] {
    let (outcome, requests) = submit(read_required(), read);
    let refusal = outcome.unwrap_err();
    assert_eq!(refusal.code, code);
    assert!(refusal.body["error"].as_str().unwrap().contains(error), "{refusal:?}");
    let mut record = json!({
      "session_id": "session",
      "name": "thread_reply",
      "target": "synthetic:thread",
      "text": "5 tests failed.",
    });
    record.as_object_mut().unwrap().extend(recorded.as_object().unwrap().clone());
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1], (COLD_READ_CHECK_PATH.to_string(), record));
  }
}

/// The reply-language hold: the post's rejection names `wrong_language`, and the submission exits 3 with the server's
/// reason, like the cold-read hold.
#[test]
fn a_language_hold_exits_3_with_the_servers_reason() {
  let detail = json!({
    "error": "wrong_language",
    "message": "the reply is in Chinese but the thread expects English: the new messages set it",
    "expected": "en",
    "basis": "message",
    "reply": "zh",
  });
  let rejected =
    CliExit::contract(json!({"error": detail, "code": "server_error", "effect": "none"}), 1);
  let requests = RefCell::new(Vec::new());
  let outcome = run_reply(
    "session",
    "5 tests failed.",
    ("check", json!({"read_required": false})),
    ("post", json!({"request": "post"})),
    |endpoint, body| {
      requests.borrow_mut().push((endpoint.to_string(), body));
      if endpoint == "post" { Err(rejected.clone()) } else { Ok(json!({"read_required": false})) }
    },
    |_, _| panic!("a check that asks for no read starts no reader"),
  );

  let held = outcome.unwrap_err();
  assert_eq!(held.code, 3);
  assert_eq!(held.body["error"]["error"], "wrong_language");
  assert_eq!(
    held.body["error"]["message"],
    "the reply is in Chinese but the thread expects English: the new messages set it"
  );
  assert_eq!(requests.borrow().len(), 2, "the check ran and the post was attempted");
}
