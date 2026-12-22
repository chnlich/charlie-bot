//! `charliebot discord`: a run may not read a foreign session's chat, and the read and reply verbs pass their fields
//! through.

use serde_json::{Value, json};

use super::stub::start_stub;
use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_plain_read_refuses_foreign_session_under_run_env() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[]);
  sandbox.configure(stub.port, "");
  let manager = sandbox.directory("home/sessions/manager-session");

  let finished = run(
    sandbox
      .charliebot(&["discord", "read", "--session", "child-session"])
      .current_dir(&manager)
      .env("CHARLIEBOT_SESSION_ID", "manager-session"),
  );

  assert_eq!(finished.code, 2);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert!(stub.sent().is_empty(), "a refused read sent {:?}", stub.routes());
}

#[test]
#[ignore = "integration"]
fn test_read_passes_before_and_limit_through() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"messages": [], "read_point_id": null, "more_older": false}}),
  ]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&[
    "discord",
    "read",
    "--before",
    "1234567890123456789",
    "--limit",
    "5",
    "--session",
    "abc",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/discord/read"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["session_id"], "abc");
  assert_eq!(sent[0].body["before"], "1234567890123456789");
  assert_eq!(sent[0].body["limit"], 5);
}

#[test]
#[ignore = "integration"]
fn test_reply_posts_the_file_text_for_the_cwd_session_and_prints_the_readback() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read_required": false, "findings": [], "target": "discord:synthetic-thread"}}),
    json!({"status": 200, "body": {"posted": true, "text": "the answer", "chars": 10, "chunks": 1}}),
  ]);
  sandbox.configure(stub.port, "");
  sandbox.write("reply.md", "the answer");
  let reply = sandbox.root().join("reply.md");

  let finished = run(&mut sandbox.charliebot(&[
    "discord",
    "reply",
    "--file",
    reply.to_str().expect("a UTF-8 path"),
    "--session",
    "abc",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["posted"], true);
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/discord/reply-check", "POST /api/internal/discord/reply"]
  );
  let sent = stub.sent();
  assert_eq!(sent[0].body["session_id"], "abc");
  assert_eq!(sent[0].body["text"], "the answer");
  assert_eq!(sent[1].body["session_id"], "abc");
  assert_eq!(sent[1].body["text"], "the answer");
}
