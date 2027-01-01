//! On a real server, each kind of change reaches its row: `charliebot state check` finds no difference soon after the
//! last one.

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_services::test_home;
use charliebot_shell_harness::{built_binary, repo_root};
use serde_json::{Value, json};
use support::Server;

/// A model turn: it answers at once, or runs long while the home holds `slow`, so a stop has a run to stop.
const MODEL: &str = r#"#!/usr/bin/env bash
[[ -e $CHARLIEBOT_HOME/slow ]] && exec sleep 40
printf '%s\n' '{"type":"session","session_id":"synthetic"}'
printf '%s\n' '{"type":"thought","text":"done"}'
printf '%s\n' '{"type":"result","completed":true,"usage":{"input_tokens":1,"output_tokens":1}}'
"#;

fn request(server: &Server, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
  let text = body.map(Value::to_string).unwrap_or_default();
  let mut stream = TcpStream::connect(("127.0.0.1", server.port())).expect("the server accepts");
  stream.set_read_timeout(Some(Duration::from_secs(60))).expect("a read timeout");
  write!(
    stream,
    "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
    text.len()
  )
  .expect("the request is sent");
  let mut response = String::new();
  stream.read_to_string(&mut response).expect("the response is read");
  let (head, body) = response.split_once("\r\n\r\n").expect("a head");
  let status = head.split_whitespace().nth(1).expect("a code").parse().expect("a number");
  (status, serde_json::from_str(body).unwrap_or_else(|_| json!(body)))
}

fn call(server: &Server, method: &str, path: &str, body: &Value) -> Value {
  let (status, answer) = request(server, method, path, Some(body));
  assert!(status < 300, "{method} {path}: {status} {answer}");
  answer
}

fn create(server: &Server, body: &Value) -> String {
  call(server, "POST", "/api/sessions/", body)["id"].as_str().expect("an id").to_string()
}

/// The runs of `id`, once `done` holds for them.
fn runs_when(server: &Server, id: &str, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
  let deadline = Instant::now() + Duration::from_secs(30);
  loop {
    let (status, answer) = request(server, "GET", &format!("/api/sessions/{id}/runs"), None);
    assert_eq!(status, 200, "{answer}");
    let runs = answer
      .as_array()
      .or_else(|| answer["runs"].as_array())
      .or_else(|| answer["items"].as_array())
      .unwrap_or_else(|| panic!("a run list: {answer}"))
      .clone();
    if done(&runs) {
      return runs;
    }
    assert!(Instant::now() < deadline, "the runs of {id} never settled: {runs:?}");
    thread::sleep(Duration::from_millis(100));
  }
}

fn ended(runs: &[Value]) -> bool {
  !runs.is_empty() && runs.iter().all(|run| !run["ended_at"].is_null())
}

/// The changes of one session's life: create, rename, star, move, send, run start and end, fork, permanent delete,
/// close both ways and reopen; with `stop`, also a stop request and a retry.
fn lifecycle(server: &Server, home: &Path, n: usize, stop: bool) {
  let root = create(server, &json!({"name": format!("root {n}")}));
  let other = create(server, &json!({"name": format!("other {n}")}));
  let child = create(
    server,
    &json!({"request_id": format!("c{n}"), "name": format!("child {n}"), "task_parent_id": root,
      "profile": "manager"}),
  );
  let node = format!("/api/sessions/{child}");
  call(server, "PATCH", &node, &json!({"name": format!("renamed {n}")}));
  call(server, "POST", &format!("{node}/star"), &json!({}));
  call(server, "PATCH", &node, &json!({"task_parent_id": other}));
  let send = |key: &str| {
    call(
      server,
      "POST",
      &format!("/api/chat/{child}/message"),
      &json!({"content": "a made-up request", "request_id": key}),
    )
  };
  send(&format!("s{n}"));
  runs_when(server, &child, ended);
  if stop {
    fs::write(home.join("slow"), "").expect("the marker");
    send(&format!("t{n}"));
    let open = runs_when(server, &child, |runs| runs.iter().any(|run| run["ended_at"].is_null()));
    let run = open.iter().find(|run| run["ended_at"].is_null()).expect("a live run");
    let run = run["id"].as_str().expect("a run id").to_string();
    call(server, "POST", &format!("{node}/runs/{run}/cancel"), &json!({"request_id": "stop"}));
    fs::remove_file(home.join("slow")).expect("the marker goes");
    runs_when(server, &child, ended);
    call(server, "POST", &format!("{node}/retry"), &json!({"request_id": "again", "run_id": run}));
    runs_when(server, &child, ended);
  }
  let fork = call(server, "POST", &format!("{node}/fork"), &json!({}));
  let fork = fork["id"].as_str().expect("the fork's id").to_string();
  let gone = create(server, &json!({"name": format!("gone {n}")}));
  call(server, "DELETE", &format!("/api/sessions/{gone}/permanent"), &json!({}));
  call(server, "POST", &format!("{node}/archive"), &json!({"request_id": format!("a{n}")}));
  call(server, "POST", &format!("{node}/unarchive"), &json!({}));
  runs_when(server, &fork, ended);
  call(
    server,
    "POST",
    &format!("/api/sessions/{fork}/cancel"),
    &json!({"request_id": format!("k{n}"), "reason": "not needed"}),
  );
}

fn state_check(home: &Path) -> Output {
  Command::new(built_binary("charliebot"))
    .env("CHARLIEBOT_HOME", home)
    .args(["state", "check"])
    .output()
    .expect("the check runs")
}

/// The check passes within two seconds of the last change.
fn assert_rows_follow(home: &Path) {
  let deadline = Instant::now() + Duration::from_secs(2);
  loop {
    let output = state_check(home);
    if output.status.success() {
      return;
    }
    assert!(
      Instant::now() < deadline,
      "state check: {}{}",
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
    thread::sleep(Duration::from_millis(100));
  }
}

#[test]
#[ignore = "integration"]
fn each_change_reaches_its_row() {
  let root = tempfile::tempdir().expect("a root");
  let home = root.path().join("home");
  let bin = root.path().join("bin");
  fs::create_dir_all(&home).expect("the home");
  fs::create_dir_all(&bin).expect("the stand-in directory");
  let model = bin.join("charlie-code");
  fs::write(&model, MODEL).expect("the stand-in");
  fs::set_permissions(&model, fs::Permissions::from_mode(0o755)).expect("the stand-in runs");
  let path = format!("{}:/usr/bin:/bin", bin.display());
  let log = root.path().join("server.log");
  let server = Server::start_with_config(
    root.path(),
    &home,
    &log,
    &built_binary("charliebot-server"),
    &repo_root(),
    &[("PATH", path.as_str())],
    |port| {
      let body = format!(
        "server:\n  host: 127.0.0.1\n  port: {port}\n  session_memory_max_mb: 0\n  session_swap_max_mb: 0\n  \
         session_tasks_max: 0\n  min_free_disk_gib: 0\n  enable_local_work_guard: false\nbackends:\n  options:\n    \
         - id: clc-synthetic\n      label: Synthetic\n      type: charlie-code\n      model: synthetic-model\n      \
         api_base: http://127.0.0.1:9/v1\n  calls:\n    probe: clc-synthetic\n    new_session: clc-synthetic\n"
      );
      test_home::config_with_workspace(&home, &body)
    },
  );
  lifecycle(&server, &home, 0, true);
  assert_rows_follow(&home);
  thread::scope(|scope| {
    for n in 1..=50 {
      let (server, home) = (&server, &home);
      scope.spawn(move || lifecycle(server, home, n, false));
    }
  });
  assert_rows_follow(&home);
}
