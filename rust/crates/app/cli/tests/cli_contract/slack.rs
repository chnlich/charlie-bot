//! `charliebot slack`: the reply verb posts the file's text, and the ack verb sends each message id with its thread.

use serde_json::{Value, json};

use super::stub::start_stub;
use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_reply_posts_the_file_text_for_the_cwd_session_and_prints_the_readback() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read_required": false, "findings": [], "target": "slack:synthetic-thread"}}),
    json!({"status": 200, "body": {"posted": true, "chars": 10, "chunks": 1, "over_budget": false}}),
  ]);
  sandbox.configure(stub.port, "");
  sandbox.write("reply.md", "the answer");
  let reply = sandbox.root().join("reply.md");

  let finished = run(&mut sandbox.charliebot(&[
    "slack",
    "reply",
    "--file",
    reply.to_str().expect("a UTF-8 path"),
    "--thread",
    "1700000000.000100",
    "--session",
    "abc",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["posted"], true);
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/slack/reply-check", "POST /api/internal/slack/reply"]
  );
  let sent = stub.sent();
  for request in &sent {
    assert_eq!(request.body["session_id"], "abc");
    assert_eq!(request.body["text"], "the answer");
    assert_eq!(request.body["thread"], "1700000000.000100");
  }
  assert!(sent[0].body.get("pictures").is_none());
  assert_eq!(sent[1].body["pictures"], json!([]));
}

#[test]
#[ignore = "integration"]
fn slack_ack_takes_each_id_and_its_thread() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"acked": 2, "read_point_ts": "1700000001.000200"}}),
  ]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&[
    "slack",
    "ack",
    "--message-id",
    "1700000000.000100",
    "--message-id",
    "1700000001.000200",
    "--thread",
    "1700000000.000100",
    "--session",
    "abc",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/slack/ack"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["session_id"], "abc");
  assert_eq!(sent[0].body["message_ids"], json!(["1700000000.000100", "1700000001.000200"]));
  assert_eq!(sent[0].body["thread"], "1700000000.000100");
}
