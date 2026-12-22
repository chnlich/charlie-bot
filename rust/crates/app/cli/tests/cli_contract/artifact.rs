//! `charliebot artifact check` in a manager session: the cold read goes to the server, and a refusal fails the check.

use serde_json::{Value, json};

use super::stub::start_stub;
use super::support::{CHECKOUT, Sandbox, run};

const TRIGGER: &str = "where are we?";

/// A manager session `session` whose page is the shipped sitrep template. The check reads the prompts from the
/// sandbox's repo, so the shipped prompts are copied there.
fn sandbox_with_manager_page(session: &str) -> Sandbox {
  let sandbox = Sandbox::new();
  let template = std::fs::read_to_string(format!("{CHECKOUT}/prompts/sitrep_template.html"))
    .expect("the sitrep template");
  let cold_read = std::fs::read_to_string(format!("{CHECKOUT}/prompts/cold_read.md"))
    .expect("the cold-read prompt");
  sandbox.write("home/page.html", &template);
  sandbox.write_executable("home/repo/rust/crates/runtime/agents/gh_wrapper/gh", "#!/bin/sh\n");
  sandbox.write_executable("home/repo/rust/crates/runtime/agents/ssh_guard/ssh", "#!/bin/sh\n");
  sandbox.write("home/repo/prompts/sitrep_template.html", &template);
  sandbox.write("home/repo/prompts/cold_read.md", &cold_read);
  sandbox.write(
    &format!("home/sessions/{session}/metadata.json"),
    &format!("{{\"id\": \"{session}\", \"name\": \"S\", \"profile\": \"manager\"}}"),
  );
  sandbox
}

fn check(sandbox: &Sandbox, session: &str) -> super::support::Finished {
  let page = sandbox.home().join("page.html");
  run(
    sandbox
      .charliebot(&[
        "artifact",
        "check",
        page.to_str().expect("a UTF-8 path"),
        "--genre",
        "sitrep",
        "--trigger",
        TRIGGER,
      ])
      .env("CHARLIEBOT_SESSION_ID", session)
      .env("CHARLIEBOT_REPO_ROOT", sandbox.home().join("repo")),
  )
}

#[test]
#[ignore = "integration"]
fn test_cli_in_a_manager_session_delegates_the_cold_read() {
  let sandbox = sandbox_with_manager_page("sess-manager-1");
  let stub = start_stub(&[json!({"status": 200, "body": {
    "session_id": "child-1",
    "parent_session_id": "sess-manager-1",
    "run_id": "run-1",
    "thread_id": "run-1",
    "description": "cold read",
  }})]);
  sandbox.configure(stub.port, "");

  let finished = check(&sandbox, "sess-manager-1");

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
  let sent = stub.sent();
  let body: &Value = &sent[0].body;
  assert_eq!(body["session_id"], "sess-manager-1");
  assert_eq!(body["task_type"], "cold-read");
  assert_eq!(body["cold_read"]["genre"], "sitrep");
  assert_eq!(body["cold_read"]["trigger"], TRIGGER);
  assert_eq!(
    body["cold_read"]["page_path"],
    sandbox.home().join("page.html").to_str().expect("a UTF-8 path")
  );
  assert!(
    body["request_id"].as_str().expect("a request id").starts_with("cold-read:sess-manager-1:"),
    "{body}"
  );
}

#[test]
#[ignore = "integration"]
fn test_cli_in_a_manager_session_exits_1_when_the_server_refuses() {
  let sandbox = sandbox_with_manager_page("sess-manager-2");
  let stub = start_stub(&[
    json!({"status": 422, "body": {"detail": "delegation blocked"}}),
    json!({"status": 500, "body": {"detail": "no version"}}),
  ]);
  sandbox.configure(stub.port, "");

  let finished = check(&sandbox, "sess-manager-2");

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  let refusal = finished.stderr_json();
  assert!(refusal["error"].as_str().is_some_and(|message| !message.is_empty()), "{refusal}");
  assert_eq!(refusal["code"], "server_error");
  assert_eq!(refusal["effect"], "none");
  assert_eq!(stub.routes(), ["POST /api/internal/delegate", "GET /api/internal/version"]);
}
