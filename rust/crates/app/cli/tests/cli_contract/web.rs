//! `charliebot web status set` and `charliebot web reply`: the checks that run before a post, and the posts.
//!
//! A check runs an agent CLI from the sandbox's `bin/`. Each test writes the script that the check's answer needs.

use serde_json::{Value, json};
use std::path::PathBuf;

use super::stub::{RecordedRequest, start_stub};
use super::support::{CHECKOUT, Finished, Sandbox, reader_command as web, run};

/// Write a config whose pool `pool_id` holds `members`, each a `cc-claude` option, with every call routed through it.
fn configure_pool(sandbox: &Sandbox, port: u16, pool_id: &str, members: &[&str]) {
  let mut extra = String::from("backends:\n  pools:\n");
  extra += &format!("    - {{id: {pool_id}, label: Pool, members: [{}]}}\n", members.join(", "));
  extra += "  calls:\n";
  for call in ["worker", "improve", "verify", "review", "cold_read", "probe", "autoname", "triage"]
  {
    extra += &format!("    {call}: {pool_id}\n");
  }
  extra += "  options:\n";
  for member in members {
    extra += &format!(
      "    - id: {member}\n      label: {member}\n      type: cc-claude\n      billing: payg\n      model: {member}-test\n"
    );
  }
  sandbox.configure(port, &extra);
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

/// What one read of `run_two_reads` does: the lines its stub model prints, or `None` for a model that fails.
type ModelAnswer = Option<&'static [&'static str]>;

const NOW_FINDING: ModelAnswer = Some(&["(1) none.", "(2) \"QX-7\"", "(3) none.", "(4) none."]);
const REMAINING_FAILING_ITEM: ModelAnswer =
  Some(&["No.", "OWNERSHIP: item 1: the parent takes the next step."]);

/// Run a `status set` that needs both a Now read and a Remaining read. Each read's stub model marks its start and answers
/// only once the other read has started, so the two reads of a sequential set both fail.
fn run_two_reads(now: ModelAnswer, remaining: ModelAnswer) -> (Finished, Vec<RecordedRequest>) {
  let sandbox = Sandbox::new();
  // The later requests of the two branches arrive in either order, so one body answers each of them.
  let later = json!({"status": 200, "body": {
    "web_status": {"now": "Old step", "waiting": []}, "descendants": [], "children": [], "derived_waiting": [],
    "holds": ["FAIL Remaining: the server's finding"]
  }});
  let stub = start_stub(&[
    json!({"status": 200, "body": {
      "unread": [], "now_round": {"held_reads": 0, "replay": null}, "remaining": ["Draft the index"], "turn_text": ""
    }}),
    later.clone(),
    later.clone(),
    later.clone(),
    later,
  ]);
  sandbox.configure(stub.port, "");
  configure_pool(&sandbox, stub.port, "pool", &["claude-light"]);
  let root = sandbox.root().display().to_string();
  let read = |this: &str, other: &str, answer: ModelAnswer| {
    let reply = match answer {
      Some(lines) => {
        let lines: Vec<String> = lines.iter().map(|line| format!("'{line}'")).collect();
        format!("printf '%s\\n' {}", lines.join(" "))
      }
      None => format!("echo {this}-down >&2; exit 1"),
    };
    format!(
      ": > '{root}/{this}'; i=0; while [ ! -e '{root}/{other}' ]; do i=$((i+1)); [ $i -le 100 ] || \
       {{ echo alone >&2; exit 1; }}; /bin/sleep 0.05; done; {reply}"
    )
  };
  sandbox.write_executable(
    "bin/claude",
    &format!(
      "#!/bin/sh\ncase \"$(/bin/cat)\" in\n*'Draft the index'*) {} ;;\n*) {} ;;\nesac\n",
      read("remaining", "now", remaining),
      read("now", "remaining", now)
    ),
  );
  let status = write_session_file(
    &sandbox,
    "status.json",
    r#"{"now": "Reading QX-7", "remaining": ["Draft the index"]}"#,
  );

  let finished = run(&mut web(
    &sandbox,
    &["web", "status", "set", "--file", status.to_str().expect("a UTF-8 path"), "--session", "abc"],
  ));
  (finished, stub.sent())
}

/// The names of the check records the set stored, sorted. No request may store the status.
fn stored_checks(sent: &[RecordedRequest]) -> Vec<String> {
  let stores_status = |request: &RecordedRequest| {
    request.method == "POST" && request.path == "/api/internal/web/status"
  };
  assert!(!sent.iter().any(stores_status), "{sent:?}");
  let mut names: Vec<String> = sent
    .iter()
    .filter(|request| request.path == "/api/internal/web/cold-read-check")
    .map(|request| request.body["name"].as_str().expect("a record name").to_string())
    .collect();
  names.sort();
  names
}

/// Assert that `text` holds the `parts` in order.
fn assert_in_order(text: &str, parts: &[&str]) {
  let mut rest = text;
  for part in parts {
    let at =
      rest.find(part).unwrap_or_else(|| panic!("{part:?} is missing or out of order in:\n{text}"));
    rest = &rest[at + part.len()..];
  }
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_runs_the_now_and_remaining_reads_together() {
  let (finished, sent) = run_two_reads(NOW_FINDING, REMAINING_FAILING_ITEM);

  assert_eq!(finished.code, 3, "{}{}", finished.stdout, finished.stderr);
  assert_eq!(stored_checks(&sent), ["now", "remaining"]);
  assert_in_order(
    &finished.stdout,
    &[
      "Remaining:\nBackend: claude-light",
      "QX-7",
      "FAIL Remaining: the server's finding",
      "Nothing was stored.",
    ],
  );
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_prints_a_held_remaining_read_when_the_now_read_gets_no_answer() {
  let (finished, sent) = run_two_reads(None, REMAINING_FAILING_ITEM);

  assert_eq!(finished.code, 1, "{}{}", finished.stdout, finished.stderr);
  assert_eq!(stored_checks(&sent), ["remaining"]);
  assert_in_order(
    &finished.stdout,
    &["Remaining:\nBackend: claude-light", "FAIL Remaining: the server's finding"],
  );
  assert!(finished.stderr.starts_with("attempt claude-light failed"), "{}", finished.stderr);
  assert!(finished.stderr.contains("now-down"), "{}", finished.stderr);
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_prints_the_now_findings_when_the_remaining_read_gets_no_answer() {
  let (finished, sent) = run_two_reads(NOW_FINDING, None);

  assert_eq!(finished.code, 1, "{}{}", finished.stdout, finished.stderr);
  assert_eq!(stored_checks(&sent), ["now"]);
  assert!(finished.stdout.contains("QX-7"), "{}", finished.stdout);
  assert!(!finished.stdout.contains("Remaining:"), "{}", finished.stdout);
  assert!(finished.stderr.contains("remaining-down"), "{}", finished.stderr);
}

#[test]
#[ignore = "integration"]
fn test_the_cli_status_set_prints_both_failures_when_neither_read_gets_an_answer() {
  let (finished, sent) = run_two_reads(None, None);

  assert_eq!(finished.code, 1, "{}{}", finished.stdout, finished.stderr);
  assert_eq!(stored_checks(&sent), Vec::<String>::new());
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert_in_order(&finished.stderr, &["now-down", "remaining-down"]);
}

/// The reader's one question is which sentences differ from the turn record. A reply that states no source and asks for
/// a decision with no link passes a read that finds no difference, and the reader receives only the reply, the record
/// and that question.
#[test]
#[ignore = "integration"]
fn test_the_cli_web_reply_posts_on_first_submission_without_a_reader() {
  let sandbox = Sandbox::new();
  let unread = json!({"status": 200, "body": {"unread": true, "code_findings": []}});
  let stub = start_stub(&[
    unread,
    json!({"status": 200, "body": {"posted": true, "chars": 17, "over_budget": false}}),
  ]);
  sandbox.configure(stub.port, "");
  configure_pool(&sandbox, stub.port, "pool", &["claude-light"]);
  let seen = sandbox.root().join("reader-input");
  sandbox.write_executable("bin/claude", &format!("#!/bin/sh\n: > '{}'\nexit 1\n", seen.display()));
  let reply = write_session_file(&sandbox, "reply.md", "三项测试失败。");
  let passed = run(&mut web(
    &sandbox,
    &["web", "reply", "--file", reply.to_str().expect("a UTF-8 path"), "--session", "abc"],
  ));

  assert_eq!(passed.code, 0, "{}{}", passed.stdout, passed.stderr);
  assert!(!seen.exists());
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/web/reply/unread", "POST /api/internal/web/reply"]
  );
}

#[test]
#[ignore = "integration"]
fn test_the_cli_web_reply_third_submission_of_sent_back_reply_posts() {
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

/// The status checks run on `backends.calls.probe`, and a page runs on `backends.calls.cold_read`: each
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
  ]);
  sandbox.configure(
    stub.port,
    concat!(
      "backends:\n  calls:\n    probe: status-option\n    cold_read: text-option\n  options:\n",
      "    - {id: status-option, label: S, type: cc-claude, billing: payg, model: status-model}\n",
      "    - {id: text-option, label: T, type: cc-claude, billing: payg, model: text-model}\n",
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
  let template = std::fs::read_to_string(format!("{CHECKOUT}/prompts/sitrep_template.html"))
    .expect("the sitrep template");
  sandbox.write("home/page.html", &template);
  let page = sandbox.home().join("page.html");
  let path = |file: &PathBuf| file.to_str().expect("a UTF-8 path").to_string();

  let commands = [
    ("status-model", vec!["web", "status", "set", "--session", "abc", "--file"], path(&now)),
    ("status-model", vec!["web", "status", "set", "--session", "abc", "--file"], path(&remaining)),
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
