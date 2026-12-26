//! `charliebot web status set` and `charliebot web reply`: the checks that run before a post, and the posts.
//!
//! A check runs an agent CLI from the sandbox's `bin/`. Each test writes the script that the check's answer needs.

use serde_json::{Value, json};
use std::path::PathBuf;

use super::stub::start_stub;
use super::support::{CHECKOUT, Sandbox, run};

/// Write a config whose pool `pool_id` holds `members`, each a `cc-claude` option, with every call routed through it.
fn configure_pool(sandbox: &Sandbox, port: u16, pool_id: &str, members: &[&str]) {
  let mut extra = String::from("backends:\n  pools:\n");
  extra += &format!(
    "    - {{id: {pool_id}, label: Pool, rule: rotate, members: [{}]}}\n",
    members.join(", ")
  );
  extra += "  calls:\n";
  for call in ["worker", "improve", "verify", "review", "cold_read", "probe", "autoname", "triage"]
  {
    extra += &format!("    {call}: {pool_id}\n");
  }
  extra += "  options:\n";
  for member in members {
    extra += &format!(
      "    - id: {member}\n      label: {member}\n      type: cc-claude\n      model: {member}-test\n"
    );
  }
  sandbox.configure(port, &extra);
}

/// Run the CLI with the sandbox's `bin/` as its whole `PATH`, so the stub agent CLI answers the check. The checks read
/// their prompts from the checkout, so `CHARLIEBOT_REPO_ROOT` names it.
fn web(sandbox: &Sandbox, args: &[&str]) -> std::process::Command {
  let mut command = sandbox.charliebot(args);
  command.env("PATH", sandbox.root().join("bin")).env("CHARLIEBOT_REPO_ROOT", CHECKOUT);
  command
}

/// Write an input under the named session's directory, as the session-scoped `--file` commands require.
fn write_session_file(sandbox: &Sandbox, name: &str, content: &str) -> PathBuf {
  sandbox.write(&format!("home/sessions/abc/{name}"), content);
  sandbox.home().join("sessions/abc").join(name)
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_holds_a_remaining_item_that_fails_the_ownership_rule_with_exit_three() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {
      "unread": [],
      "remaining": ["Hand the review to the parent"],
      "previous_remaining": ["Milestone"],
      "turn_text": "[2026-01-01T00:00:00] user: a milestone was reached\n[2026-01-01T00:00:01] agent: done"
    }}),
    json!({"status": 200, "body": {"web_status": {"waiting": []}, "descendants": [], "children": [], "derived_waiting": []}}),
    json!({"status": 200, "body": {"remaining_sha256": "digest", "holds": ["FAIL Remaining: the server's finding"]}}),
  ]);
  sandbox.configure(stub.port, "");
  configure_pool(&sandbox, stub.port, "pool", &["claude-light"]);
  sandbox.write_executable(
    "bin/claude",
    "#!/bin/sh\n/bin/cat > /dev/null\nprintf '%s\\n' 'No. The item hands its review to the parent.' 'OWNERSHIP: item 1: the next step after its wait belongs to the parent session.'\n",
  );
  let status = write_session_file(
    &sandbox,
    "status.json",
    r#"{"remaining": ["Hand the review to the parent"]}"#,
  );

  let finished = run(&mut web(
    &sandbox,
    &["web", "status", "set", "--file", status.to_str().expect("a UTF-8 path"), "--session", "abc"],
  ));

  assert_eq!(finished.code, 3, "{}", finished.stderr);
  assert!(finished.stdout.contains("FAIL Remaining: the server's finding"), "{}", finished.stdout);
  assert_eq!(
    stub.routes(),
    [
      "POST /api/internal/web/status/unread",
      "GET /api/internal/web/status",
      "POST /api/internal/web/cold-read-check",
    ]
  );
  let sent = stub.sent();
  assert_eq!(sent[2].body["backend"], "claude-light");
  assert_eq!(sent[2].body["name"], "remaining");
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_fails_when_the_session_tree_read_fails_without_posting_status() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"unread": [], "now_round": {"held_reads": 0, "replay": null}}}),
    json!({"status": 200, "body": {"web_status": {"now": "Old step"}, "descendants": [], "children": [], "derived_waiting": []}}),
    json!({"status": 200, "body": {"now_sha256": "digest"}}),
    json!({"status": 500, "body": {"detail": "the session tree read failed"}}),
    json!({"status": 500, "body": {"detail": "no version"}}),
  ]);
  sandbox.configure(stub.port, "");
  configure_pool(&sandbox, stub.port, "probe-pool", &["probe-option"]);
  sandbox.write_executable(
    "bin/claude",
    "#!/bin/sh\n/bin/cat > /dev/null\nprintf '%s\\n' '(1) none.' '(2) none.' '(3) \"The worker reports back here.\"' '(4) none.'\n",
  );
  let status = write_session_file(&sandbox, "status.json", r#"{"now": "New step"}"#);

  let finished = run(&mut web(
    &sandbox,
    &["web", "status", "set", "--file", status.to_str().expect("a UTF-8 path"), "--session", "abc"],
  ));

  assert_eq!(finished.code, 1);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  assert_eq!(refusal["code"], "server_error");
  assert_eq!(refusal["effect"], "none");
  assert_eq!(
    stub.routes(),
    [
      "POST /api/internal/web/status/unread",
      "GET /api/internal/web/status",
      "POST /api/internal/web/cold-read-check",
      "GET /api/sessions/tree",
      "GET /api/internal/version",
    ]
  );
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_posts_the_file_and_prints_the_stored_status_as_one_json_line_file() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"unread": []}}),
    json!({"status": 200, "body": {"goal": "g", "now": "n", "waiting": [], "updated_at": "2026-10-16T21:00:00+00:00"}}),
    // The post-write read-back the set verifies against the written table.
    json!({"status": 200, "body": {"web_status": {"goal": "g", "now": "n", "waiting": [], "updated_at": "2026-10-16T21:00:00+00:00"}}}),
  ]);
  sandbox.configure(stub.port, "");
  let status = write_session_file(&sandbox, "status.json", r#"{"goal": "g"}"#);

  let finished = run(&mut sandbox.charliebot(&[
    "web",
    "status",
    "set",
    "--file",
    status.to_str().expect("a UTF-8 path"),
    "--session",
    "abc",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(finished.stdout.lines().count(), 1, "{}", finished.stdout);
  let stored: Value =
    serde_json::from_str(finished.stdout.trim()).expect("the stored status is JSON");
  assert_eq!(stored["goal"], "g");
  assert_eq!(
    stub.routes(),
    [
      "POST /api/internal/web/status/unread",
      "POST /api/internal/web/status",
      "GET /api/internal/web/status"
    ]
  );
  let sent = stub.sent();
  assert_eq!(sent[1].body["session_id"], "abc");
  assert_eq!(sent[1].body["text"], r#"{"goal": "g"}"#);
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_prints_each_backend_error_and_records_no_failed_item() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"unread": [
    {"text": "Approve the deploy", "context": "The release is ready now. Options are deploy or wait; deploy is recommended.", "link": null}
  ]}})]);
  sandbox.configure(stub.port, "");
  configure_pool(&sandbox, stub.port, "pool", &["claude-a", "claude-b"]);
  sandbox
    .write_executable("bin/claude", "#!/bin/sh\n/bin/cat > /dev/null\necho boom >&2\nexit 1\n");
  let status = write_session_file(
    &sandbox,
    "status.json",
    r#"{"waiting": [{"text": "Approve the deploy", "context": "The release is ready now. Options are deploy or wait; deploy is recommended.", "link": null}]}"#,
  );

  let finished = run(&mut web(
    &sandbox,
    &["web", "status", "set", "--file", status.to_str().expect("a UTF-8 path"), "--session", "abc"],
  ));

  assert_eq!(finished.code, 1);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let attempts: Vec<&str> = finished.stderr.lines().collect();
  assert_eq!(attempts.len(), 2, "{}", finished.stderr);
  assert!(attempts[0].starts_with("attempt claude-a failed"), "{}", finished.stderr);
  assert!(attempts[1].starts_with("attempt claude-b failed"), "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/web/status/unread"]);
}

/// The reader's one question is which sentences differ from the turn record. A reply that states no source and asks for
/// a decision with no link passes a read that finds no difference, and the reader receives only the reply, the record
/// and that question.
#[test]
#[ignore = "integration"]
fn test_the_cli_web_reply_is_read_against_the_turn_record_alone() {
  let sandbox = Sandbox::new();
  let turn_text = "[2026-01-01T00:00:00] tool result: 3 tests failed";
  let unread = json!({"status": 200, "body": {"unread": true, "code_findings": [], "round": 1, "turn_text": turn_text}});
  let stub = start_stub(&[
    unread.clone(),
    json!({"status": 200, "body": {"posted": true, "chars": 17, "over_budget": false}}),
    unread,
    json!({"status": 200, "body": {"reply_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}}),
  ]);
  sandbox.configure(stub.port, "");
  configure_pool(&sandbox, stub.port, "pool", &["claude-light"]);
  let seen = sandbox.root().join("reader-input");
  let reader = |answer: &str| {
    sandbox.write_executable(
      "bin/claude",
      &format!("#!/bin/sh\n/bin/cat > '{}'\nprintf '%s\\n' '{answer}'\n", seen.display()),
    );
  };
  let text = "队列现在是空的，应该没问题。要不要上线？";
  let reply = write_session_file(&sandbox, "reply.md", text);
  let submit = || {
    run(&mut web(
      &sandbox,
      &["web", "reply", "--file", reply.to_str().expect("a UTF-8 path"), "--session", "abc"],
    ))
  };

  reader("(1) none");
  let passed = submit();

  assert_eq!(passed.code, 0, "{}{}", passed.stdout, passed.stderr);
  let input = std::fs::read_to_string(&seen).expect("the reader ran");
  assert!(
    input.contains(&format!("{text}\n\nTURN RECORD\n{turn_text}\n\nThe piped input is")),
    "{input}"
  );

  reader("(1) 测试全部通过。 record: 3 tests failed");
  let held = submit();

  assert_eq!(held.code, 3, "{}", held.stderr);
  assert!(held.stdout.contains("record: 3 tests failed"), "{}", held.stdout);
  assert_eq!(
    stub.routes(),
    [
      "POST /api/internal/web/reply/unread",
      "POST /api/internal/web/reply",
      "POST /api/internal/web/reply/unread",
      "POST /api/internal/web/cold-read-check"
    ]
  );
  assert_eq!(stub.sent()[3].body["findings"], json!(["测试全部通过。 record: 3 tests failed"]));
}

#[test]
#[ignore = "integration"]
fn test_the_cli_web_reply_second_submission_of_sent_back_reply_posts() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"unread": false, "remaining_findings": ["bare commit hash a6799847a stands without a readable name"]}}),
    json!({"status": 200, "body": {"posted": true, "chars": 17, "over_budget": false}}),
  ]);
  sandbox.configure(stub.port, "");
  let reply = write_session_file(&sandbox, "reply.md", "已合并 a6799847a 修复状态折叠。");

  let finished = run(&mut sandbox.charliebot(&[
    "web",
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
    ["POST /api/internal/web/reply/unread", "POST /api/internal/web/reply"]
  );
  let sent = stub.sent();
  assert_eq!(sent[1].body["text"], "已合并 a6799847a 修复状态折叠。");
}

#[test]
#[ignore = "integration"]
fn test_session_scoped_file_commands_refuse_outside_files_and_missing_session_directories() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[]);
  sandbox.configure(stub.port, "");
  sandbox.directory("home/sessions/abc");
  sandbox.write("outside.json", r#"{"goal": "g"}"#);
  let outside = sandbox.root().join("outside.json");

  let outside_result = run(&mut web(
    &sandbox,
    &[
      "web",
      "status",
      "set",
      "--file",
      outside.to_str().expect("a UTF-8 path"),
      "--session",
      "abc",
    ],
  ));

  assert_ne!(outside_result.code, 0, "{}", outside_result.stderr);
  assert!(outside_result.stdout.is_empty(), "{}", outside_result.stdout);
  assert!(stub.routes().is_empty(), "a refused input reached the server: {:?}", stub.routes());

  let missing_result = run(&mut web(
    &sandbox,
    &[
      "web",
      "status",
      "set",
      "--file",
      outside.to_str().expect("a UTF-8 path"),
      "--session",
      "missing-session",
    ],
  ));

  assert_ne!(missing_result.code, 0, "{}", missing_result.stderr);
  assert!(missing_result.stdout.is_empty(), "{}", missing_result.stdout);
  assert!(stub.routes().is_empty(), "a refused input reached the server: {:?}", stub.routes());
}

/// The status checks run on `backends.calls.probe`, and a web reply and a page run on `backends.calls.cold_read`: each
/// command calls the model of its class. The stub CLI records the model and fails, which ends each command there.
#[test]
#[ignore = "integration"]
fn test_each_one_shot_check_runs_on_the_model_of_its_call_class() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"unread": [], "now_round": {"held_reads": 0, "replay": null}}}),
    json!({"status": 200, "body": {"web_status": {"now": "Old step"}, "descendants": [], "children": [], "derived_waiting": []}}),
    json!({"status": 200, "body": {"unread": [], "remaining": ["Milestone"], "turn_text": ""}}),
    json!({"status": 200, "body": {"web_status": {"waiting": []}, "descendants": [], "children": [], "derived_waiting": []}}),
    json!({"status": 200, "body": {"unread": true, "code_findings": [], "round": 1, "turn_text": ""}}),
  ]);
  sandbox.configure(
    stub.port,
    concat!(
      "backends:\n  calls:\n    probe: status-option\n    cold_read: text-option\n  options:\n",
      "    - {id: status-option, label: S, type: cc-claude, model: status-model}\n",
      "    - {id: text-option, label: T, type: cc-claude, model: text-model}\n",
    ),
  );
  let log = sandbox.root().join("models.log");
  sandbox.write_executable(
    "bin/claude",
    &format!(
      "#!/bin/sh\n/bin/cat > /dev/null\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
      log.display()
    ),
  );
  let now = write_session_file(&sandbox, "now.json", r#"{"now": "New step"}"#);
  let remaining = write_session_file(&sandbox, "remaining.json", r#"{"remaining": ["Milestone"]}"#);
  let reply = write_session_file(&sandbox, "reply.md", "Deploy plan A.");
  let template = std::fs::read_to_string(format!("{CHECKOUT}/prompts/sitrep_template.html"))
    .expect("the sitrep template");
  sandbox.write("home/page.html", &template);
  let page = sandbox.home().join("page.html");
  let path = |file: &PathBuf| file.to_str().expect("a UTF-8 path").to_string();

  let commands = [
    ("status-model", vec!["web", "status", "set", "--session", "abc", "--file"], path(&now)),
    ("status-model", vec!["web", "status", "set", "--session", "abc", "--file"], path(&remaining)),
    ("text-model", vec!["web", "reply", "--session", "abc", "--file"], path(&reply)),
    (
      "text-model",
      vec!["artifact", "check", "--genre", "sitrep", "--trigger", "where are we?"],
      path(&page),
    ),
  ];
  for (model, mut args, file) in commands {
    let _ = std::fs::remove_file(&log);
    args.push(&file);
    let finished = run(&mut web(&sandbox, &args));
    let calls = std::fs::read_to_string(&log)
      .unwrap_or_else(|_| panic!("{args:?} called no model: {}", finished.stderr));
    assert!(
      calls.lines().all(|call| call.contains(&format!("--model {model} "))),
      "{args:?}: {calls}"
    );
  }
}
