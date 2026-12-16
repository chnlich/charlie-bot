//! The `charliebot session` verbs: a readback after a lost response, a refusal's exit code, a pid that did not exit,
//! and the paged dialog read.

use serde_json::{Value, json};

use super::stub::start_stub;
use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_session_archive_readback_resolves_to_own_archived_fact_on_sent_but_lost() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write(
    "home/sessions/sess-archive/data/chat_events.jsonl",
    "{\"id\": \"d467e277-a0ef-5fea-a98d-8e92d11da29c\", \"type\": \"task_closed\", \"request_id\": \"req-archive-1\", \
     \"outcome\": \"archived\"}\n",
  );

  let finished = run(&mut sandbox.charliebot(&["session", "archive", "sess-archive", "--request-id", "req-archive-1"]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["task_state"], "archived");
  assert_eq!(answer["closed_event_id"], "d467e277-a0ef-5fea-a98d-8e92d11da29c");
  assert_eq!(stub.routes(), ["POST /api/sessions/sess-archive/archive"]);
  assert_eq!(stub.sent()[0].body["request_id"], "req-archive-1");
}

#[test]
#[ignore = "integration"]
fn test_session_cancel_readback_resolves_to_own_task_closed_fact_on_sent_but_lost() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  // An earlier cancel of the same session sits before the request's own fact and must not be chosen.
  sandbox.write(
    "home/sessions/sess-cancel/data/chat_events.jsonl",
    "{\"id\": \"338235ae-5c36-568d-b5c5-f4037a924fc6\", \"type\": \"task_closed\", \"request_id\": \"req-earlier\", \
     \"outcome\": \"cancelled\"}\n\
     {\"id\": \"c42cb464-5a01-5314-9fbd-876ef6f73267\", \"type\": \"task_closed\", \"request_id\": \"req-cancel-1\", \
     \"outcome\": \"cancelled\"}\n",
  );

  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "cancel",
    "sess-cancel",
    "--reason",
    "superseded",
    "--request-id",
    "req-cancel-1",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["task_state"], "cancelled");
  assert_eq!(answer["closed_event_id"], "c42cb464-5a01-5314-9fbd-876ef6f73267");
  assert_eq!(stub.routes(), ["POST /api/sessions/sess-cancel/cancel"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["request_id"], "req-cancel-1");
  assert_eq!(sent[0].body["reason"], "superseded");
}

#[test]
#[ignore = "integration"]
fn test_session_reparent_readback_resolves_to_its_own_fact_on_sent_but_lost() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write(
    "home/sessions/task-moved/data/chat_events.jsonl",
    "{\"id\": \"fact-earlier\", \"type\": \"task_reparented\", \"timestamp\": \"2001-01-01T00:00:00+00:00\", \
     \"actor\": \"agent\", \"source_session_id\": \"task-moved\", \"previous_parent_id\": \"task-old-parent\", \
     \"task_parent_id\": \"task-new-parent\", \"caller_session_id\": \"task-manager\", \"carried_subtree_prompt\": null}\n\
     {\"id\": \"fact-own\", \"type\": \"task_reparented\", \"timestamp\": \"2099-01-01T00:00:00+00:00\", \
     \"actor\": \"agent\", \"source_session_id\": \"task-moved\", \"previous_parent_id\": \"task-old-parent\", \
     \"task_parent_id\": \"task-new-parent\", \"caller_session_id\": \"task-manager\", \"carried_subtree_prompt\": null}\n",
  );

  let finished = run(
    sandbox
      .charliebot(&["session", "reparent", "task-moved", "--parent", "task-new-parent"])
      .env("CHARLIEBOT_SESSION_ID", "task-manager")
      .env("CHARLIEBOT_RUN_TOKEN", "synthetic-run-token"),
  );

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["reparented_event_id"], "fact-own");
  assert_eq!(stub.routes(), ["PATCH /api/sessions/task-moved"]);
  let sent = stub.sent();
  assert_eq!(sent[0].authorization.as_deref(), Some("Bearer synthetic-run-token"));
  assert_eq!(sent[0].caller_session.as_deref(), Some("task-manager"));
  assert_eq!(sent[0].body["task_parent_id"], "task-new-parent");
}

#[test]
#[ignore = "integration"]
fn test_session_reparent_readback_reports_outcome_unknown_without_its_own_fact() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  // The facts before the send, from an operator, and under another parent are not this request's fact.
  sandbox.write(
    "home/sessions/task-moved/data/chat_events.jsonl",
    "{\"id\": \"fact-before-send\", \"type\": \"task_reparented\", \"timestamp\": \"2001-01-01T00:00:00+00:00\", \
     \"actor\": \"agent\", \"source_session_id\": \"task-moved\", \"previous_parent_id\": \"task-old-parent\", \
     \"task_parent_id\": \"task-new-parent\", \"caller_session_id\": \"task-manager\", \"carried_subtree_prompt\": null}\n\
     {\"id\": \"fact-operator\", \"type\": \"task_reparented\", \"timestamp\": \"2099-01-01T00:00:00+00:00\", \
     \"actor\": \"user\", \"source_session_id\": \"task-moved\", \"previous_parent_id\": \"task-old-parent\", \
     \"task_parent_id\": \"task-new-parent\", \"caller_session_id\": null, \"carried_subtree_prompt\": null}\n\
     {\"id\": \"fact-other-parent\", \"type\": \"task_reparented\", \"timestamp\": \"2099-01-01T00:00:00+00:00\", \
     \"actor\": \"agent\", \"source_session_id\": \"task-moved\", \"previous_parent_id\": \"task-old-parent\", \
     \"task_parent_id\": \"task-other-parent\", \"caller_session_id\": \"task-manager\", \"carried_subtree_prompt\": null}\n",
  );

  let finished = run(
    sandbox
      .charliebot(&["session", "reparent", "task-moved", "--parent", "task-new-parent"])
      .env("CHARLIEBOT_SESSION_ID", "task-manager")
      .env("CHARLIEBOT_RUN_TOKEN", "synthetic-run-token"),
  );

  assert_eq!(finished.code, 1);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  assert_eq!(refusal["code"], "outcome_unknown");
  assert_eq!(refusal["effect"], "unknown");
  assert_eq!(stub.routes(), ["PATCH /api/sessions/task-moved"]);
}

#[test]
#[ignore = "integration"]
fn test_cancel_with_unobserved_run_prints_pid_and_exits_nonzero() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"id": "worker-1", "stopped_runs": [{"run_id": "run-1", "outcome": null}]}}),
    json!({"status": 200, "body": {"items": [{"id": "run-1", "pid": 12345}], "next_cursor": null}}),
  ]);
  sandbox.configure(stub.port, "");

  let finished =
    run(&mut sandbox.charliebot(&["session", "cancel", "worker-1", "--reason", "stop", "--request-id", "cancel-1"]));

  assert_eq!(finished.code, 1);
  assert!(finished.stderr.contains("12345"), "the pid is not named: {}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert!(answer["stopped_runs"][0]["outcome"].is_null());
  assert_eq!(stub.routes(), ["POST /api/sessions/worker-1/cancel", "GET /api/sessions/worker-1/runs"]);
  assert_eq!(stub.sent()[1].query, "limit=500");
}

#[test]
#[ignore = "integration"]
fn test_cli_session_send_maps_a_422_refusal_to_exit_2() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 422, "body": {"detail": "Message is over the limit. Write the long content to a file."}}),
    json!({"status": 200, "body": {"sha": "cafe567", "started_at": "2026-01-02T03:04:05+00:00"}}),
  ]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "send",
    "target-id",
    "--message",
    "the build is green",
    "--session",
    "caller-id",
  ]));

  assert_eq!(finished.code, 2, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  assert_eq!(refusal["code"], "server_error", "{}", finished.stderr);
  assert_eq!(refusal["effect"], "none", "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/session-message", "GET /api/internal/version"]);
  assert_eq!(stub.sent()[0].body["target_session_id"], "target-id");
}

#[test]
#[ignore = "integration"]
fn test_cli_session_send_no_wake_queues_the_message() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"status": "queued"}})]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "send",
    "target-id",
    "--message",
    "the build is green",
    "--session",
    "caller-id",
    "--no-wake",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["status"], "queued");
  assert_eq!(stub.routes(), ["POST /api/internal/session-message"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["target_session_id"], "target-id");
  assert_eq!(sent[0].body["content"], "the build is green");
  assert_eq!(sent[0].body["no_wake"], true);
}

#[test]
#[ignore = "integration"]
fn test_dialog_joins_pages_ascending() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {
      "session": {"id": "abc", "name": "abc", "archive_offset": 0},
      "messages": [
        {"role": "user", "content": "second ask", "timestamp": "2026-07-10T08:00:02Z", "event_index": 2, "id": "legacy:2"},
        {"role": "assistant", "content": "second answer", "timestamp": "2026-07-10T08:00:03Z", "event_index": 3, "id": "legacy:3"}
      ],
      "pending_draft": null, "event_count": 9, "oldest_message_ordinal": 2, "has_more": true
    }}),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "user", "content": "first ask", "timestamp": "2026-07-10T08:00:00Z", "event_index": 0, "id": "legacy:0"},
        {"role": "assistant", "content": "first answer", "timestamp": "2026-07-10T08:00:01Z", "event_index": 1, "id": "legacy:1"}
      ],
      "has_more": false, "next_before": 0
    }}),
  ]);
  sandbox.configure(stub.port, "");
  let session_dir = sandbox.directory("home/sessions/abc");

  let finished = run(sandbox.charliebot(&["session", "dialog"]).current_dir(&session_dir));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let headers: Vec<&str> = finished.stdout.lines().filter(|line| line.starts_with("## ")).collect();
  let events: Vec<&str> = headers.iter().map(|header| header.rsplit(' ').next().unwrap()).collect();
  assert_eq!(events, ["0", "1", "2", "3"], "{}", finished.stdout);
  assert_eq!(stub.routes(), ["GET /api/sessions/abc/bootstrap", "GET /api/sessions/abc/events"]);
  assert_eq!(stub.sent()[1].query, "before=2&limit=200");
}

#[test]
#[ignore = "integration"]
fn test_dialog_archived_session_starts_from_bootstrap_cursor() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {
      "session": {"id": "abc", "name": "abc", "archive_offset": 0},
      "messages": [
        {"role": "user", "content": "newest ask", "timestamp": "2026-07-10T08:00:09Z", "event_index": 1009, "id": "legacy:1009"}
      ],
      "pending_draft": null, "event_count": 1010, "oldest_message_ordinal": 1005, "has_more": true
    }}),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "assistant", "content": "middle answer", "timestamp": "2026-07-10T08:00:06Z", "event_index": 1006, "id": "legacy:1006"}
      ],
      "has_more": true, "next_before": 805
    }}),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "user", "content": "oldest ask", "timestamp": "2026-07-10T08:00:03Z", "event_index": 1003, "id": "legacy:1003"},
        {"role": "assistant", "content": "oldest answer", "timestamp": "2026-07-10T08:00:04Z", "event_index": 1004, "id": "legacy:1004"}
      ],
      "has_more": false, "next_before": 0
    }}),
  ]);
  sandbox.configure(stub.port, "");
  let session_dir = sandbox.directory("home/sessions/abc");

  let finished = run(sandbox.charliebot(&["session", "dialog", "--session", "abc"]).current_dir(&session_dir));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let events: Vec<&str> = finished
    .stdout
    .lines()
    .filter(|line| line.starts_with("## "))
    .map(|header| header.rsplit(' ').next().unwrap())
    .collect();
  assert_eq!(events, ["1003", "1004", "1006", "1009"], "{}", finished.stdout);
  assert_eq!(
    stub.routes(),
    ["GET /api/sessions/abc/bootstrap", "GET /api/sessions/abc/events", "GET /api/sessions/abc/events"]
  );
  let sent = stub.sent();
  assert_eq!(sent[1].query, "before=1005&limit=200");
  assert_eq!(sent[2].query, "before=805&limit=200");
}
