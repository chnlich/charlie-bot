//! `charliebot plan`: approve and close post the plan id of the session the working directory names.

use serde_json::json;

use super::stub::start_stub;
use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_plan_approve_posts_plan_id() {
  let sandbox = Sandbox::new();
  let stub =
    start_stub(&[json!({"status": 200, "body": {"plan": 1, "v": 1, "state": "approved"}})]);
  sandbox.configure(stub.port, "");
  let session = sandbox.directory("home/sessions/abc");

  let finished = run(sandbox.charliebot(&["plan", "approve", "--plan", "1"]).current_dir(&session));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/plan/approve"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["session_id"], "abc");
  assert_eq!(sent[0].body["plan_id"], 1);
}

#[test]
#[ignore = "integration"]
fn test_plan_close_posts_completed() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"plan": 1, "state": "completed"}})]);
  sandbox.configure(stub.port, "");
  let session = sandbox.directory("home/sessions/abc");

  let finished = run(
    sandbox
      .charliebot(&["plan", "close", "--plan", "1", "--as", "completed"])
      .current_dir(&session),
  );

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/plan/close"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["session_id"], "abc");
  assert_eq!(sent[0].body["plan_id"], 1);
  assert_eq!(sent[0].body["close_as"], "completed");
}
