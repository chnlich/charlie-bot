//! The shared client rules through a real process: the operator key goes out as a bearer token, JSON output stays
//! UTF-8 under a C locale, and a send from a session directory is accepted when the environment or the flag names
//! the same session, and refused when a flag names another one.

use serde_json::json;

use super::stub::start_stub;
use super::support::{Sandbox, run, session_message_file};

#[test]
#[ignore = "integration"]
fn test_bearer_header_carries_the_operator_key_on_a_session_send() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"status": "accepted"}})]);
  sandbox.configure(stub.port, "");
  sandbox.write("home/credentials.yaml", "charliebot:\n  access_key: secret\n");

  let message = session_message_file(&sandbox, "caller-id", "relay this");
  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "send",
    "target-id",
    "--file",
    &message,
    "--session",
    "caller-id",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/session-message"]);
  let sent = stub.sent();
  assert_eq!(sent[0].authorization.as_deref(), Some("Bearer secret"));
  assert_eq!(sent[0].body["target_session_id"], "target-id");
}

#[test]
#[ignore = "integration"]
fn test_json_output_keeps_non_ascii_under_a_c_locale() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"now": "中文"}})]);
  sandbox.configure(stub.port, "");

  let finished = run(sandbox.charliebot(&["session", "tree"]).env("LANG", "C").env("LC_ALL", "C"));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.contains("中文"), "{}", finished.stdout);
}

#[test]
#[ignore = "integration"]
fn test_session_env_outranks_a_cwd_in_another_session_dir() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"status": "accepted"}})]);
  sandbox.configure(stub.port, "");
  let other = sandbox.directory("home/sessions/other-session");

  let message = session_message_file(&sandbox, "env-session", "x");
  let finished = run(
    sandbox
      .charliebot(&["session", "send", "target-id", "--file", &message])
      .current_dir(&other)
      .env("CHARLIEBOT_SESSION_ID", "env-session"),
  );

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/session-message"]);
}

#[test]
#[ignore = "integration"]
fn test_session_flag_that_agrees_with_the_cwd_session_is_accepted() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"status": "accepted"}})]);
  sandbox.configure(stub.port, "");
  let cwd = sandbox.directory("home/sessions/same-session");
  let message = session_message_file(&sandbox, "same-session", "x");

  let finished = run(
    sandbox
      .charliebot(&[
        "session",
        "send",
        "target-id",
        "--file",
        &message,
        "--session",
        "same-session",
      ])
      .current_dir(&cwd),
  );

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/session-message"]);
}

#[test]
#[ignore = "integration"]
fn test_session_flag_that_disagrees_with_the_cwd_session_refuses_and_sends_nothing() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[]);
  sandbox.configure(stub.port, "");
  let cwd = sandbox.directory("home/sessions/cwd-session");
  let message = session_message_file(&sandbox, "arg-session", "x");

  let finished = run(
    sandbox
      .charliebot(&["session", "send", "target-id", "--file", &message, "--session", "arg-session"])
      .current_dir(&cwd),
  );

  assert_eq!(finished.code, 2, "{}", finished.stderr);
  assert!(stub.sent().is_empty(), "the refused send reached the server: {:?}", stub.routes());
}
