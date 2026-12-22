//! `charliebot improve`: the stop verb, and the readback of a started loop after a lost response.

use serde_json::{Value, json};

use super::stub::start_stub;
use super::support::{Sandbox, run};

/// The child session of loop 7 of session `s1`.
const LOOP_CHILD: &str = "530758f0-0695-5e00-bdc5-befa3f1fdc6a";

#[test]
#[ignore = "integration"]
fn test_improve_stop_cli_posts_to_stop_endpoint_and_prints_stopped() {
  let sandbox = Sandbox::new();
  let stub =
    start_stub(&[json!({"status": 200, "body": {"status": "stopped", "session_id": "s1"}})]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&["improve", "stop", "--session", "s1"]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(finished.stdout.trim(), "stopped");
  assert_eq!(stub.routes(), ["POST /api/internal/improve/stop"]);
  assert_eq!(stub.sent()[0].body["session_id"], "s1");
}

#[test]
#[ignore = "integration"]
fn test_main_prints_readback_loop_and_child_when_the_response_is_lost() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write("goal.md", "optimize");
  // Loop 3 ran another goal; loop 7 is this request's loop, with its child session.
  sandbox
    .write("home/sessions/s1/metadata.json", r#"{"id":"s1","name":"manager","profile":"manager"}"#);
  sandbox.write("home/sessions/s1/loops/3/goal.md", "a different goal");
  sandbox.write("home/sessions/s1/loops/7/goal.md", "optimize");
  sandbox.write(
    &format!("home/sessions/{LOOP_CHILD}/metadata.json"),
    &json!({
      "id": LOOP_CHILD,
      "name": "Improve loop 7",
      "profile": "worker",
      "task_parent_id": "s1",
      "task": {"goal": "optimize"},
    })
    .to_string(),
  );
  let root = sandbox.root().to_str().expect("a UTF-8 path").to_string();
  let goal = sandbox.root().join("goal.md");

  let finished = run(&mut sandbox.charliebot(&[
    "improve",
    "start",
    "--session",
    "s1",
    "--repo",
    &root,
    "--base-branch",
    "main",
    "--goal-file",
    goal.to_str().expect("a UTF-8 path"),
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["status"], "started");
  assert_eq!(answer["loop_id"], 7);
  assert_eq!(answer["child_session_id"], LOOP_CHILD);
  assert_eq!(stub.routes(), ["POST /api/internal/improve"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["session_id"], "s1");
  assert_eq!(sent[0].body["iterations"], 3);
  assert_eq!(sent[0].body["goal"], "optimize");
  assert_eq!(sent[0].body["merge_back"], false);
}

#[test]
#[ignore = "integration"]
fn test_main_reports_outcome_unknown_without_a_loop() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write("goal.md", "optimize");
  let root = sandbox.root().to_str().expect("a UTF-8 path").to_string();
  let goal = sandbox.root().join("goal.md");

  let finished = run(&mut sandbox.charliebot(&[
    "improve",
    "start",
    "--session",
    "s1",
    "--repo",
    &root,
    "--base-branch",
    "main",
    "--goal-file",
    goal.to_str().expect("a UTF-8 path"),
  ]));

  assert_eq!(finished.code, 1);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert_eq!(finished.stderr_json()["code"], "outcome_unknown");
  assert_eq!(stub.routes(), ["POST /api/internal/improve"]);
}
