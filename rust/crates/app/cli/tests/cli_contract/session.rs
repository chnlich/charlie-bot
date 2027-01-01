//! The `charliebot session` verbs: a readback after a lost response, a refusal's exit code, a pid that did not exit,
//! and the paged dialog read.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::real_server;
use super::stub::start_stub;
use super::support::{Sandbox, run, run_with_stdin, session_message_file};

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

  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "archive",
    "sess-archive",
    "--request-id",
    "req-archive-1",
  ]));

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

  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "cancel",
    "worker-1",
    "--reason",
    "stop",
    "--request-id",
    "cancel-1",
  ]));

  assert_eq!(finished.code, 1);
  assert!(finished.stderr.contains("12345"), "the pid is not named: {}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert!(answer["stopped_runs"][0]["outcome"].is_null());
  assert_eq!(
    stub.routes(),
    ["POST /api/sessions/worker-1/cancel", "GET /api/sessions/worker-1/runs"]
  );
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

  let message = session_message_file(&sandbox, "caller-id", "the build is green");
  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "send",
    "target-id",
    "--file",
    &message,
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
fn test_cli_session_send_refuses_message_and_takes_file_only() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"status": "accepted"}})]);
  sandbox.configure(stub.port, "");

  let refused = run(&mut sandbox.charliebot(&[
    "session",
    "send",
    "target-id",
    "--message",
    "the build is green",
    "--session",
    "caller-id",
  ]));
  assert_ne!(refused.code, 0, "--message was accepted: {}", refused.stdout);
  assert!(stub.sent().is_empty(), "the refused --message reached the server: {:?}", stub.routes());

  let message = session_message_file(&sandbox, "caller-id", "the build is green");
  let accepted = run(&mut sandbox.charliebot(&[
    "session",
    "send",
    "target-id",
    "--file",
    &message,
    "--session",
    "caller-id",
  ]));
  assert_eq!(accepted.code, 0, "{}", accepted.stderr);
  assert_eq!(stub.sent()[0].body["content"], "the build is green");
}

#[test]
#[ignore = "integration"]
fn test_cli_session_send_file_dash_posts_the_exact_stdin_body() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"status": "accepted"}})]);
  sandbox.configure(stub.port, "");

  // Quotes, `$`, backticks and a second line: the characters that `--message` on the command line used to alter.
  let body = "build \"green\" with $HOME and `date`\nsecond line\n";
  let finished = run_with_stdin(
    &mut sandbox.charliebot(&[
      "session",
      "send",
      "target-id",
      "--file",
      "-",
      "--session",
      "caller-id",
    ]),
    body,
  );

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/session-message"]);
  assert_eq!(stub.sent()[0].body["target_session_id"], "target-id");
  assert_eq!(stub.sent()[0].body["content"], body);
}

#[test]
#[ignore = "integration"]
fn test_cli_session_send_no_wake_queues_the_message() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"status": "queued"}})]);
  sandbox.configure(stub.port, "");

  let message = session_message_file(&sandbox, "caller-id", "the build is green");
  let finished = run(&mut sandbox.charliebot(&[
    "session",
    "send",
    "target-id",
    "--file",
    &message,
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
  assert_eq!(stub.sent()[1].query, "before=2&limit=4000");
}

/// `--turns` keeps the bounded read's page: its walk stops once the fetched pages hold the turn count's
/// separators, so each request stays small.
#[test]
#[ignore = "integration"]
fn test_dialog_turns_pages_at_the_bounded_limit() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {
      "session": {"id": "abc", "name": "abc", "archive_offset": 0},
      "messages": [
        {"role": "user", "content": "second ask", "timestamp": "2026-07-10T08:00:04Z", "event_index": 4, "id": "legacy:4"},
        {"role": "assistant", "content": "second answer", "timestamp": "2026-07-10T08:00:05Z", "event_index": 5, "id": "legacy:5"}
      ],
      "pending_draft": null, "event_count": 6, "oldest_message_ordinal": 4, "has_more": true
    }}),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "separator", "timestamp": "2026-07-10T08:00:00Z", "event_index": 0, "id": "legacy:0"},
        {"role": "user", "content": "first ask", "timestamp": "2026-07-10T08:00:01Z", "event_index": 1, "id": "legacy:1"},
        {"role": "assistant", "content": "first answer", "timestamp": "2026-07-10T08:00:02Z", "event_index": 2, "id": "legacy:2"},
        {"role": "separator", "timestamp": "2026-07-10T08:00:03Z", "event_index": 3, "id": "legacy:3"}
      ],
      "has_more": false, "next_before": 0
    }}),
  ]);
  sandbox.configure(stub.port, "");
  let session_dir = sandbox.directory("home/sessions/abc");

  let finished =
    run(sandbox.charliebot(&["session", "dialog", "--turns", "1"]).current_dir(&session_dir));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.contains("last 1 turns"), "{}", finished.stdout);
  assert_eq!(stub.routes(), ["GET /api/sessions/abc/bootstrap", "GET /api/sessions/abc/events"]);
  assert_eq!(stub.sent()[1].query, "before=4&limit=200");
}

/// The newest page the bootstrap holds, starting at ordinal 1005: an assistant reply the dialog skips, a platform
/// summon and a user message it keeps.
fn user_dialog_bootstrap() -> Value {
  json!({"status": 200, "body": {
    "session": {"id": "abc", "name": "abc", "archive_offset": 0},
    "messages": [
      {"role": "assistant", "content": "bootstrap reply", "timestamp": "2026-07-10T08:00:05Z", "event_index": 1005, "id": "legacy:1005"},
      {"role": "agent_message", "content": "summon text", "timestamp": "2026-07-10T08:00:06Z", "event_index": 1006, "id": "legacy:1006", "slack": {"event_id": "Ev1"}},
      {"role": "user", "content": "newest ask", "timestamp": "2026-07-10T08:00:09Z", "event_index": 1009, "id": "legacy:1009"}
    ],
    "pending_draft": null, "event_count": 1010, "oldest_message_ordinal": 1005, "has_more": true
  }})
}

/// The dialog `user_dialog_bootstrap` and the two older pages print under `--from user`, oldest first.
fn user_dialog_expected() -> String {
  [
    "## agent_message · 2026-07-10T08:00:01Z · event 800",
    "earlier summon",
    "",
    "## user · 2026-07-10T08:00:03Z · event 1003",
    "oldest ask",
    "",
    "## agent_message · 2026-07-10T08:00:06Z · event 1006",
    "summon text",
    "",
    "## user · 2026-07-10T08:00:09Z · event 1009",
    "newest ask",
  ]
  .join("\n")
    + "\n"
}

/// A server that filters the events route answers each `from=user` page with its dialog messages only, and the CLI
/// prints them with no further request per page: the bootstrap and one request per answer.
#[test]
#[ignore = "integration"]
fn test_dialog_from_user_prints_the_answers_of_a_filtering_server() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    user_dialog_bootstrap(),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "user", "content": "oldest ask", "timestamp": "2026-07-10T08:00:03Z", "event_index": 1003, "id": "legacy:1003"}
      ],
      "has_more": true, "next_before": 805
    }}),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "agent_message", "content": "earlier summon", "timestamp": "2026-07-10T08:00:01Z", "event_index": 800, "id": "legacy:800", "slack": {"event_id": "Ev0"}}
      ],
      "has_more": false, "next_before": 0
    }}),
  ]);
  sandbox.configure(stub.port, "");
  let session_dir = sandbox.directory("home/sessions/abc");

  let finished =
    run(sandbox.charliebot(&["session", "dialog", "--from", "user"]).current_dir(&session_dir));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(finished.stdout, user_dialog_expected());
  assert_eq!(
    stub.routes(),
    [
      "GET /api/sessions/abc/bootstrap",
      "GET /api/sessions/abc/events",
      "GET /api/sessions/abc/events"
    ]
  );
  let sent = stub.sent();
  assert_eq!(sent[1].query, "before=1005&limit=200&from=user");
  assert_eq!(sent[2].query, "before=805&limit=200&from=user");
}

/// A server without the `from` parameter answers every message of each page. The CLI filters each page itself and
/// prints the same dialog.
#[test]
#[ignore = "integration"]
fn test_dialog_from_user_prints_the_same_dialog_from_a_server_without_the_filter() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    user_dialog_bootstrap(),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "user", "content": "oldest ask", "timestamp": "2026-07-10T08:00:03Z", "event_index": 1003, "id": "legacy:1003"},
        {"role": "assistant", "content": "oldest answer", "timestamp": "2026-07-10T08:00:04Z", "event_index": 1004, "id": "legacy:1004"}
      ],
      "has_more": true, "next_before": 805
    }}),
    json!({"status": 200, "body": {
      "messages": [
        {"role": "agent_message", "content": "earlier summon", "timestamp": "2026-07-10T08:00:01Z", "event_index": 800, "id": "legacy:800", "slack": {"event_id": "Ev0"}},
        {"role": "assistant", "content": "earlier answer", "timestamp": "2026-07-10T08:00:02Z", "event_index": 801, "id": "legacy:801"}
      ],
      "has_more": false, "next_before": 0
    }}),
  ]);
  sandbox.configure(stub.port, "");
  let session_dir = sandbox.directory("home/sessions/abc");

  let finished =
    run(sandbox.charliebot(&["session", "dialog", "--from", "user"]).current_dir(&session_dir));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(finished.stdout, user_dialog_expected());
  assert_eq!(stub.routes().len(), 3);
}

/// Events in the dialog log of the real-server test. The bootstrap holds the newest 20,000 of these 44,000 events, so the
/// page walk of 200-event pages takes 120 requests for the rest. Each thousandth event is a user message and each
/// thousandth-plus-500 a platform summon; the rest are replies.
const DIALOG_LOG_EVENTS: usize = 44_000;

fn dialog_log_event(index: usize) -> Value {
  let mut event = match index % 1000 {
    999 => json!({"type": "user", "content": format!("ask {index}")}),
    500 => {
      json!({"type": "agent_message", "content": format!("summon {index}"), "slack": {"event_id": format!("Ev{index}")}})
    }
    _ => json!({"type": "assistant", "content": format!("reply {index}")}),
  };
  event["id"] = json!(format!("event-{index}"));
  event["timestamp"] = json!("2026-07-10T08:00:00Z");
  event
}

/// `session dialog --from user` against the routes of a real server: the filtering server answers the dialog in one
/// events request, and the CLI prints the same text as the page walk of a server without the filter, which answers
/// every page.
#[ignore = "integration"]
#[tokio::test]
async fn test_dialog_from_user_over_real_routes_prints_the_page_walk_in_at_most_five_requests() {
  use std::sync::Arc;
  use std::sync::atomic::Ordering;

  use charliebot_agents::backend_pool::build_pool;
  use charliebot_services::hooks::PlanAnswer;
  use charliebot_services::{RuntimeHooks, test_home};
  use charliebot_session_api::build_handles;
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};

  let sandbox = Sandbox::new();
  sandbox.configure(0, "");
  // The bootstrap reads the plan registry, so the test registers the reader production wiring registers.
  let mut registry = RuntimeHooks::new();
  registry
    .plan_answer(PlanAnswer {
      read: charliebot_artifacts::plans::read_plan_answer,
      files: &[charliebot_artifacts::plans::PLANS_FILE],
    })
    .expect("the plan answer registers");
  let hooks = Arc::new(registry);
  let features = test_home::features_over(&sandbox.home(), Arc::clone(&hooks));
  let handles = build_handles(Arc::clone(&features), build_pool(&sandbox.home(), hooks, false));
  let session = features
    .store
    .create_task(
      CreateTask {
        request_id: "dialog-real-routes".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("dialog-real-routes".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("the session is created");
  let log = features.store.chat_events_path(&session.id);
  let lines: String =
    (0..DIALOG_LOG_EVENTS).map(|index| format!("{}\n", dialog_log_event(index))).collect();
  std::fs::write(&log, lines).expect("the dialog log is written");

  let filtering = real_server::start(&handles, false);
  let unfiltered = real_server::start(&handles, true);
  let args = ["session", "dialog", "--session", session.id.as_str(), "--from", "user"];

  sandbox.configure(filtering.port, "");
  let answered = run(&mut sandbox.charliebot(&args));
  let answer_requests = filtering.counts.requests.load(Ordering::Relaxed);
  let answer_events = filtering.counts.events.load(Ordering::Relaxed);

  sandbox.configure(unfiltered.port, "");
  let walked = run(&mut sandbox.charliebot(&args));
  let walk_events = unfiltered.counts.events.load(Ordering::Relaxed);

  assert_eq!(answered.code, 0, "{}", answered.stderr);
  assert_eq!(walked.code, 0, "{}", walked.stderr);
  assert!(walk_events > 100, "the page walk takes {walk_events} events requests");
  assert_eq!(answered.stdout, walked.stdout, "the answer prints the page walk's dialog");
  assert!(answered.stdout.contains("## user"), "the dialog holds user messages");
  assert!(answer_requests <= 5, "the call took {answer_requests} requests");
  assert_eq!(answer_events, 1, "one events request answers the dialog");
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

  let finished =
    run(sandbox.charliebot(&["session", "dialog", "--session", "abc"]).current_dir(&session_dir));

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
    [
      "GET /api/sessions/abc/bootstrap",
      "GET /api/sessions/abc/events",
      "GET /api/sessions/abc/events"
    ]
  );
  let sent = stub.sent();
  assert_eq!(sent[1].query, "before=1005&limit=4000");
  assert_eq!(sent[2].query, "before=805&limit=4000");
}

/// The log of the page-size comparison. The bootstrap holds the last 40 lines, so the 200-event pages cut at lines
/// 800, 600, 400, 200 and 199 (the receipt at 201 moves its page's start back to the user row at 199), and each cut
/// falls in one shape below. Every other line folds to no message.
fn dialog_history() -> Vec<Value> {
  let text = |text: &str| json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}});
  let init = json!({"type": "system", "subtype": "init"});
  let done = |run: &str| json!({"type": "master_done", "run_id": run});
  let mut log = vec![json!({"type": "assistant", "message": {"content": []}}); 1000];
  // A user message and its delivery receipt.
  log[199] = json!({"type": "user", "content": "received ask"});
  log[200] = text("step before the receipt");
  log[201] = json!({"type": "input_delivered", "input_event_id": "e-199", "run_id": "run-receipt"});
  log[202] = text("step after the receipt");
  log[203] = done("run-receipt");
  // A plan-mode exit that takes its plan from the text buffered before it.
  log[197] = text("drafted plan body");
  log[198] = json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "tu-plan-buffered", "name": "ExitPlanMode", "input": {}}]}});
  // One text stored as two rows. The newline keeps each half a body line of its own however the rows fold.
  log[399] = text("first half\n");
  log[400] = text("second half");
  log[400]["continues_text"] = json!(true);
  log[401] = done("run-text");
  // A plan-mode exit that carries its plan.
  log[403] = json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "tu-plan", "name": "ExitPlanMode", "input": {"plan": "ship the dialog page"}}]}});
  // A subagent whose call, start and own rows sit before the cut at 600 and whose notification and report sit after.
  log[595] = json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "tu-agent", "name": "Agent", "input": {
      "description": "Explore the repo", "prompt": "survey the code", "subagent_type": "general-purpose"}}]}});
  log[596] = json!({"type": "system", "subtype": "task_started", "tool_use_id": "tu-agent",
    "subagent_type": "general-purpose", "description": "Explore the repo", "prompt": "survey the code"});
  log[597] = json!({"type": "assistant", "parent_tool_use_id": "tu-agent", "message": {"content": [
    {"type": "tool_use", "id": "tu-inner", "name": "Bash", "input": {"command": "ls rust"}}]}});
  log[598] = json!({"type": "user", "parent_tool_use_id": "tu-agent", "message": {"content": [
    {"type": "tool_result", "tool_use_id": "tu-inner", "content": "inner-ok"}]}});
  // A tool call and its result.
  log[599] = json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]}});
  log[600] = json!({"type": "user", "message": {"role": "user", "content": [
    {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}});
  log[601] = text("text after the tool");
  log[602] = done("run-tool");
  log[603] = json!({"type": "system", "subtype": "task_notification", "tool_use_id": "tu-agent",
    "status": "completed", "usage": {"tool_uses": 1, "duration_ms": 5, "total_tokens": 10}});
  log[604] = json!({"type": "user", "message": {"content": [
    {"type": "tool_result", "tool_use_id": "tu-agent", "content": "agent report text"}]}});
  // A user message that no turn receives, the cut between it and its turn's start.
  log[799] = init.clone();
  log[800] = json!({"type": "user", "content": "queued mid-turn"});
  log[801] = text("answer of the queued turn");
  log[802] = done("run-queued");
  log.extend((0..40).map(|n| json!({"type": "user", "content": format!("tail ask {n}")})));
  for (index, event) in log.iter_mut().enumerate() {
    event["id"] = json!(format!("e-{index}"));
    event["timestamp"] = json!("2026-07-10T08:00:00Z");
  }
  log
}

/// The body and tool lines of a dialog print as a multiset: each block's `## ` header names its role, and every
/// other non-blank line is a body line or a `$ ` tool line. Order is not kept, so a page boundary that reorders
/// or splits a message cannot fail the comparison.
fn dialog_tokens(out: &str) -> BTreeMap<(String, char, String), usize> {
  let mut tokens = BTreeMap::new();
  let mut role = String::new();
  for line in out.lines() {
    if let Some(header) = line.strip_prefix("## ") {
      role = header.split(" · ").next().unwrap_or_default().to_string();
    } else if !line.trim().is_empty() {
      let kind = if line.starts_with("$ ") { '$' } else { 'T' };
      *tokens.entry((role.clone(), kind, line.to_string())).or_default() += 1;
    }
  }
  tokens
}

/// The tokens of `a` whose count differs from `b`'s, and of `b` whose count differs from `a`'s, for the assert
/// message of a multiset mismatch.
fn token_diffs(
  a: &BTreeMap<(String, char, String), usize>,
  b: &BTreeMap<(String, char, String), usize>,
) -> (Vec<String>, Vec<String>) {
  let diff = |x: &BTreeMap<(String, char, String), usize>,
              y: &BTreeMap<(String, char, String), usize>| {
    x.iter()
      .filter(|(token, count)| y.get(*token).copied().unwrap_or(0) != **count)
      .map(|((role, kind, text), count)| format!("{role} {kind} {text:?} x{count}"))
      .collect()
  };
  (diff(a, b), diff(b, a))
}

/// The (role, event index) of each printed block, in print order: the header's own fields.
fn dialog_headers(out: &str) -> Vec<(String, i64)> {
  out
    .lines()
    .filter(|line| line.starts_with("## "))
    .filter_map(|header| {
      let mut parts = header[3..].split(" · ");
      let role = parts.next()?.to_string();
      let event = parts.nth(1)?.strip_prefix("event ")?.parse().ok()?;
      Some((role, event))
    })
    .collect()
}

/// Whether the dialog prints a folded message: it has a body or at least one tool call.
fn dialog_prints(message: &Value) -> bool {
  let body = match message.get("content") {
    Some(Value::String(text)) => !text.is_empty(),
    Some(Value::Null) | None => false,
    Some(_) => true,
  };
  body || message.get("tools").and_then(Value::as_array).is_some_and(|tools| !tools.is_empty())
}

/// `session dialog` without `--turns` against the routes of a real server, once with the page size the read
/// sends and once with every `limit` capped at the old page size. The two walks print the same body and tool
/// lines, and the one-page read's order is the order of one whole fold of the log.
#[ignore = "integration"]
#[tokio::test]
async fn test_dialog_whole_history_prints_the_same_text_at_either_page_size() {
  use std::sync::Arc;
  use std::sync::atomic::Ordering;

  use charliebot_agents::backend_pool::build_pool;
  use charliebot_services::hooks::PlanAnswer;
  use charliebot_services::{RuntimeHooks, test_home};
  use charliebot_session_api::build_handles;
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};

  let sandbox = Sandbox::new();
  sandbox.configure(0, "");
  let mut registry = RuntimeHooks::new();
  registry
    .plan_answer(PlanAnswer {
      read: charliebot_artifacts::plans::read_plan_answer,
      files: &[charliebot_artifacts::plans::PLANS_FILE],
    })
    .expect("the plan answer registers");
  let hooks = Arc::new(registry);
  let features = test_home::features_over(&sandbox.home(), Arc::clone(&hooks));
  let handles = build_handles(Arc::clone(&features), build_pool(&sandbox.home(), hooks, false));
  let session = features
    .store
    .create_task(
      CreateTask {
        request_id: "dialog-whole-history".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("dialog-whole-history".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("the session is created");
  let log = features.store.chat_events_path(&session.id);
  let history = dialog_history();
  let lines: String = history.iter().map(|event| format!("{event}\n")).collect();
  std::fs::write(&log, lines).expect("the dialog log is written");

  let uncapped = real_server::start(&handles, false);
  let capped = real_server::start_with_limit_cap(&handles, 200);
  let args = ["session", "dialog", "--session", session.id.as_str()];

  sandbox.configure(uncapped.port, "");
  let large = run(&mut sandbox.charliebot(&args));
  let large_events = uncapped.counts.events.load(Ordering::Relaxed);

  sandbox.configure(capped.port, "");
  let small = run(&mut sandbox.charliebot(&args));
  let small_events = capped.counts.events.load(Ordering::Relaxed);

  assert_eq!(large.code, 0, "{}", large.stderr);
  assert_eq!(small.code, 0, "{}", small.stderr);
  assert_eq!(large_events, 1, "the 4000-page read takes one events request, got {large_events}");
  assert!(small_events > 1, "the capped read pages, got {small_events} events requests");

  // Body and tool lines, with multiplicity, are the same at either page size.
  let large_tokens: BTreeMap<(String, char, String), usize> = dialog_tokens(&large.stdout);
  let small_tokens: BTreeMap<(String, char, String), usize> = dialog_tokens(&small.stdout);
  let (only_large, only_small) = token_diffs(&large_tokens, &small_tokens);
  assert!(
    only_large.is_empty() && only_small.is_empty(),
    "body/tool lines differ between page sizes\nonly at 4000: {only_large:?}\nonly at 200: {only_small:?}\n--- 4000 ---\n{}\n--- 200 ---\n{}",
    large.stdout,
    small.stdout
  );

  // The subagent and plan-mode rows printed once each in both walks.
  let agent_lines = |tokens: &BTreeMap<(String, char, String), usize>| {
    tokens
      .iter()
      .filter(|((role, kind, text), _)| {
        role == "assistant" && *kind == '$' && text.starts_with("$ Agent ")
      })
      .count()
  };
  assert_eq!(agent_lines(&large_tokens), 1, "one Agent tool line at 4000");
  assert_eq!(agent_lines(&small_tokens), 1, "one Agent tool line at 200");
  for plan in ["drafted plan body", "ship the dialog page"] {
    let token = ("plan".to_string(), 'T', plan.to_string());
    assert_eq!(large_tokens.get(&token), Some(&1), "{plan} prints once at 4000");
    assert_eq!(small_tokens.get(&token), Some(&1), "{plan} prints once at 200");
  }

  // The one-page read's output has the order of one whole fold of the log.
  let (events, _) = features
    .store
    .load_chat_events_range_indexed(session.id.as_str(), 0, history.len())
    .expect("the whole log reads back");
  let folded = features.store.events_to_messages_at(&events, 0).expect("the whole log folds");
  let expected: Vec<(String, i64)> = folded
    .iter()
    .filter(|message| dialog_prints(message))
    .map(|message| {
      (
        message["role"].as_str().unwrap_or_default().to_string(),
        message["event_index"].as_i64().unwrap_or(-1),
      )
    })
    .collect();
  assert_eq!(
    dialog_headers(&large.stdout),
    expected,
    "the 4000 output is not the whole fold's order"
  );
}

#[test]
#[ignore = "integration"]
fn test_session_find_prints_names_and_says_how_much_chat_text_was_searched() {
  let sandbox = Sandbox::new();
  let row = json!({"id": "sess-1", "name": "Ship it", "state": "idle", "created_at": "2026-01-02T03:04:05Z", "text": "g"});
  let stub = start_stub(&[
    json!({"body": {"matches": [row], "total": 3, "more": false}}),
    json!({"body": {"matches": [], "total": 0, "more": false,
      "left_out": {"reason": "time_limit", "searched": 7, "total": 9}}}),
  ]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&["session", "find", "ship"]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.contains("sess-1"), "{}", finished.stdout);
  assert!(finished.stdout.contains("created 2026-01-02T03:04Z"), "{}", finished.stdout);
  assert!(finished.stdout.contains("2 further matches left out"), "{}", finished.stdout);
  assert!(finished.stdout.contains("7 of 9 open sessions"), "{}", finished.stdout);
  assert!(!finished.stdout.contains("No session matches"), "{}", finished.stdout);
  assert!(stub.sent()[0].query.contains("phase=titles"));
}

/// A chat-text search that does not answer inside the command's bound ends it with the left-out line, not a wait
/// for the whole answer.
#[test]
#[ignore = "integration"]
fn test_session_find_leaves_out_chat_text_the_server_does_not_answer_in_time() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"body": {"matches": [], "total": 0, "more": false}}),
    json!({"delay_ms": 12000, "body": {"matches": [], "total": 0, "more": false}}),
  ]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&["session", "find", "slow"]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.contains("Chat text was left out"), "{}", finished.stdout);
  assert!(finished.stdout.contains("did not answer"), "{}", finished.stdout);
}

#[test]
#[ignore = "integration"]
fn test_session_find_says_when_nothing_matches() {
  let sandbox = Sandbox::new();
  let none = json!({"body": {"matches": [], "total": 0, "more": false}});
  let stub = start_stub(&[none.clone(), none]);
  sandbox.configure(stub.port, "");

  let finished = run(&mut sandbox.charliebot(&["session", "find", &"\"".repeat(6000)]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stdout.contains("No session matches"), "{}", finished.stdout);
  assert!(finished.stdout.chars().count() < 12_000);
}
