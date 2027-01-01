//! The release entry points' shared run-kind gate, exercised against a local fake HTTP server.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use charliebot_core::run_token::RunTokenClaims;
use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use serde_json::{Value, json};

const WORKER_SESSION: &str = "worker-session";
const WORKER_RUN: &str = "worker-run";
const MANAGER_SESSION: &str = "manager-session";
const MANAGER_RUN: &str = "manager-run";
const COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SERVER_HOST: &str = "127.0.0.2";

struct Reply {
  status: u16,
  body: String,
}

struct FakeServer {
  port: u16,
  requests: Arc<Mutex<Vec<String>>>,
  thread: JoinHandle<()>,
}

impl FakeServer {
  fn start(replies: Vec<Reply>) -> Self {
    let listener = TcpListener::bind((SERVER_HOST, 0)).expect("bind the fake server");
    let port = listener.local_addr().expect("the fake server address").port();
    listener.set_nonblocking(true).expect("make the fake server nonblocking");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let thread = thread::spawn(move || {
      for reply in replies {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut stream, _) = loop {
          match listener.accept() {
            Ok(accepted) => break accepted,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
              thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("accept a /runs request: {error}"),
          }
        };
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
          let count = stream.read(&mut buffer).expect("read the /runs request");
          assert_ne!(count, 0, "the /runs request ended before its headers");
          request.extend_from_slice(&buffer[..count]);
        }
        captured
          .lock()
          .expect("the request lock")
          .push(String::from_utf8_lossy(&request).into_owned());
        let reason = if reply.status == 200 { "OK" } else { "Error" };
        write!(
          stream,
          "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
          reply.status,
          reason,
          reply.body.len(),
          reply.body
        )
        .expect("write the fake /runs response");
      }
    });
    Self { port, requests, thread }
  }

  fn finish(self) -> Vec<String> {
    self.thread.join().expect("the fake server thread");
    self.requests.lock().expect("the request lock").clone()
  }
}

struct World {
  _sandbox: Sandbox,
  scripts: PathBuf,
  release_lock: PathBuf,
  switch_logs: PathBuf,
  marker: PathBuf,
  env: Env,
}

/// The scripts the entry points load. Each entry-point world copies them from the repository.
const ENTRY_POINT_SCRIPTS: [&str; 23] = [
  "scripts/release.sh",
  "scripts/switch-server.sh",
  "scripts/systemd-user.sh",
  "scripts/home-paths.sh",
  "scripts/release/lock.sh",
  "scripts/release/executor.sh",
  "scripts/switch/live-runs.sh",
  "scripts/switch/readback.sh",
  "scripts/switch/server-state.sh",
  "scripts/switch/prior-check.sh",
  "scripts/switch/config.sh",
  "scripts/switch/state-copy.sh",
  "scripts/switch/delegation-removal.sh",
  "scripts/switch/check-session.sh",
  "scripts/switch/skill-sync.sh",
  "scripts/switch/disk.sh",
  "scripts/switch/parallel.sh",
  "scripts/switch/finish.sh",
  "scripts/switch/holder.sh",
  "scripts/switch/talk-open.sh",
  "scripts/switch/backup-alive.sh",
  "scripts/switch/missing-settings.sh",
  "scripts/switch/ready-check.sh",
];

impl World {
  /// The world of the entry-point tests: the scripts they load, the release CLI, and stubs that record each side
  /// effect.
  fn new() -> Self {
    let world = Self::with_scripts(&ENTRY_POINT_SCRIPTS);
    world._sandbox.stub("systemctl", "printf 'systemctl\\n' >> \"$CALLER_CHECK_MARKER\"\nexit 0\n");
    world
      ._sandbox
      .stub("systemd-run", "printf 'systemd-run\\n' >> \"$CALLER_CHECK_MARKER\"\nexit 1\n");
    world._sandbox.stub("gh", "printf 'gh\\n' >> \"$CALLER_CHECK_MARKER\"\nexit 1\n");
    world._sandbox.stub("git", "printf 'git\\n' >> \"$CALLER_CHECK_MARKER\"\nexit 1\n");
    world
  }

  /// The world of the gate test, which runs only the executor helper. It has no stubs: the gate runs no command that
  /// a stub replaces.
  fn gate() -> Self {
    Self::with_scripts(&["scripts/release/executor.sh"])
  }

  /// A world holding the named repository scripts, the release CLI and the environment.
  fn with_scripts(paths: &[&str]) -> Self {
    let sandbox = Sandbox::new();
    let scripts = sandbox.dir("repo/scripts");
    let home = sandbox.dir("home");
    let releases = sandbox.dir("releases");
    let marker = sandbox.root().join("side-effects.log");
    for path in paths {
      let copy = sandbox.root().join("repo").join(path);
      fs::create_dir_all(copy.parent().expect("a script path has a directory"))
        .expect("the script directory");
      fs::copy(harness::repo_root().join(path), &copy)
        .unwrap_or_else(|error| panic!("copy {path}: {error}"));
    }

    let old_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let target = releases.join(COMMIT);
    let current = releases.join(old_sha);
    fs::create_dir_all(&target).expect("the target release directory");
    fs::create_dir_all(&current).expect("the current release directory");
    symlink(old_sha, releases.join("current")).expect("the current release link");
    write_cli(&current.join("charliebot"));
    write_cli(&target.join("charliebot"));

    let mut env = sandbox.env();
    let release_lock = sandbox.root().join("release.lock");
    let switch_logs = sandbox.root().join("switch-logs");
    env.insert("HOME".into(), sandbox.root().join("operator-home").display().to_string());
    env.insert("CHARLIEBOT_HOME".into(), home.display().to_string());
    env.insert("CHARLIEBOT_RELEASES_DIR".into(), releases.display().to_string());
    env.insert(
      "CHARLIEBOT_RELEASE_LOG_DIR".into(),
      sandbox.root().join("release-logs").display().to_string(),
    );
    env.insert("CHARLIEBOT_RELEASE_LOCK".into(), release_lock.display().to_string());
    env.insert("CHARLIEBOT_LOG_DIR".into(), switch_logs.display().to_string());
    env.insert("CHARLIEBOT_REPO_ROOT".into(), sandbox.root().join("repo").display().to_string());
    env.insert(
      "CHARLIEBOT_SYSTEMD_USER_DIR".into(),
      sandbox.root().join("user-units").display().to_string(),
    );
    env.insert("XDG_RUNTIME_DIR".into(), sandbox.root().join("runtime").display().to_string());
    env.insert("DBUS_SESSION_BUS_ADDRESS".into(), "disabled:".into());
    env.insert("CALLER_CHECK_MARKER".into(), marker.display().to_string());
    env.insert("NO_PROXY".into(), SERVER_HOST.into());
    env.insert("no_proxy".into(), SERVER_HOST.into());

    Self { _sandbox: sandbox, scripts, release_lock, switch_logs, marker, env }
  }

  fn env_for(&self, port: u16, token: Option<&str>) -> Env {
    let mut env = self.env.clone();
    env.insert("CALLER_CHECK_PORT".into(), port.to_string());
    if let Some(token) = token {
      env.insert("CHARLIEBOT_RUN_TOKEN".into(), token.into());
    } else {
      env.remove("CHARLIEBOT_RUN_TOKEN");
    }
    env
  }

  fn run(&self, script: &str, env: &Env) -> Run {
    let mut command = harness::command("bash", env);
    command.arg(self.scripts.join(script));
    match script {
      "release.sh" => {
        command.arg(COMMIT);
      }
      "switch-server.sh" => {
        command.args(["rust", COMMIT]);
      }
      _ => panic!("unknown entry point {script}"),
    }
    harness::run(&mut command)
  }

  fn run_gate(&self, env: &Env) -> Run {
    let mut command = harness::command("bash", env);
    command.args([
      "-c",
      r#". "$1"; release_executor_check "$CHARLIEBOT_RELEASES_DIR/current/charliebot" "$CHARLIEBOT_HOME""#,
      "bash",
    ]);
    command.arg(self.scripts.join("release/executor.sh"));
    harness::run(&mut command)
  }

  fn has_side_effects(&self) -> bool {
    self.marker.exists() || self.release_lock.exists() || self.switch_logs.exists()
  }
}

fn write_cli(path: &Path) {
  charliebot_shell_harness::write_executable(
    path,
    r#"#!/bin/sh
if [ "$1 $2 $3" = 'config get server' ]; then
  if [ "${CALLER_CHECK_CONFIG_ERROR:-}" = 1 ]; then
    echo 'config.yaml is unreadable' >&2
    exit 1
  fi
  printf '{"host":"127.0.0.2","port":%s}\n' "$CALLER_CHECK_PORT"
else
  exit 1
fi
"#,
  );
}

fn token(session_id: &str, run_id: &str, agent: &str) -> String {
  charliebot_core::run_token::sign_run_token(
    &RunTokenClaims { session_id: session_id.into(), run_id: run_id.into(), agent: agent.into() },
    "fixture-signing-key",
  )
  .expect("the fake-server run token")
}

fn runs_page(items: Value, next_cursor: Value) -> Reply {
  Reply { status: 200, body: json!({"items": items, "next_cursor": next_cursor}).to_string() }
}

fn run_record(run_id: &str, kind: &str) -> Value {
  json!({"id": run_id, "kind": kind})
}

#[test]
fn release_refuses_unavailable_executor_before_side_effects() {
  assert_entry_point_refuses_unavailable_executor("release.sh");
}

#[test]
fn switch_refuses_unavailable_executor_before_side_effects() {
  assert_entry_point_refuses_unavailable_executor("switch-server.sh");
}

fn assert_entry_point_refuses_unavailable_executor(script: &str) {
  let world = World::new();
  let helper = world.scripts.join("release/executor.sh");
  for helper_content in [None, Some("# no check function\n"), Some("return 1\n")] {
    if let Some(content) = helper_content {
      fs::write(&helper, content).expect("write the test helper");
    } else {
      fs::remove_file(&helper).expect("remove the helper from the test copy");
    }

    let run = world.run(script, &world.env_for(0, None));

    assert_ne!(run.code, 0, "{}", run.describe());
    assert!(run.stderr.contains("release/executor.sh"), "{}", run.describe());
    assert!(!world.has_side_effects(), "{}", run.describe());
  }
}

#[test]
fn unreadable_server_address_refuses_before_side_effects() {
  let world = World::new();
  let token = token(MANAGER_SESSION, MANAGER_RUN, "manager");
  let mut env = world.env_for(0, Some(&token));
  env.insert("CALLER_CHECK_CONFIG_ERROR".into(), "1".into());

  let run = world.run("release.sh", &env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("config.yaml is unreadable"), "{}", run.describe());
  assert!(!world.has_side_effects(), "{}", run.describe());
}

#[test]
fn worker_run_is_refused_by_release_before_side_effects() {
  assert_worker_run_is_refused_by_entry_point("release.sh");
}

#[test]
fn worker_run_is_refused_by_switch_before_side_effects() {
  assert_worker_run_is_refused_by_entry_point("switch-server.sh");
}

fn assert_worker_run_is_refused_by_entry_point(script: &str) {
  let world = World::new();
  let token = token(WORKER_SESSION, WORKER_RUN, "worker");
  let server =
    FakeServer::start(vec![runs_page(json!([run_record(WORKER_RUN, "work")]), Value::Null)]);

  let run = world.run(script, &world.env_for(server.port, Some(&token)));

  assert_eq!(run.code, 1, "{}", run.describe());
  let output = format!("{}{}", run.stdout, run.stderr);
  assert!(output.contains("kind 'work'"), "{}", run.describe());
  assert!(output.contains("prompts/master.md (release executor sentence)"), "{}", run.describe());
  assert!(output.contains("prompts/worker.md (script-run task rule)"), "{}", run.describe());
  assert!(
    !world.has_side_effects(),
    "the entry point ran a git, build, or switch command: {}",
    run.describe()
  );
  let requests = server.finish();
  assert_eq!(requests.len(), 1, "{}", run.describe());
  assert!(
    requests[0].contains("GET /api/sessions/worker-session/runs?limit=500 HTTP/1.1"),
    "{:?}",
    requests
  );
  assert!(requests[0].contains(&format!("Authorization: Bearer {token}")), "{:?}", requests);
}

#[test]
fn manager_run_is_allowed_by_release() {
  assert_manager_run_is_allowed_by_entry_point("release.sh");
}

fn assert_manager_run_is_allowed_by_entry_point(script: &str) {
  let world = World::new();
  let token = token(MANAGER_SESSION, MANAGER_RUN, "manager");
  let server = FakeServer::start(vec![runs_page(
    json!([run_record(MANAGER_RUN, "manager_turn")]),
    Value::Null,
  )]);

  let run = world.run(script, &world.env_for(server.port, Some(&token)));

  let output = format!("{}{}", run.stdout, run.stderr);
  assert!(!output.contains("prompts/master.md (release executor sentence)"), "{}", run.describe());
  assert!(
    world.has_side_effects(),
    "the manager run passed the check but no later preflight ran: {}",
    run.describe()
  );
  let requests = server.finish();
  assert_eq!(requests.len(), 1, "{}", run.describe());
  assert!(requests[0].contains("/runs?limit=500 HTTP/1.1"), "{:?}", requests);
  assert!(requests[0].contains(&format!("Authorization: Bearer {token}")), "{:?}", requests);
}

#[test]
fn manager_run_is_found_after_following_the_runs_cursor() {
  let world = World::gate();
  let token = token(MANAGER_SESSION, MANAGER_RUN, "manager");
  let server = FakeServer::start(vec![
    runs_page(json!([]), json!("cursor / +")),
    runs_page(json!([run_record(MANAGER_RUN, "manager_turn")]), Value::Null),
  ]);

  let run = world.run_gate(&world.env_for(server.port, Some(&token)));

  assert_eq!(run.code, 0, "{}", run.describe());
  let requests = server.finish();
  assert_eq!(requests.len(), 2, "{}", run.describe());
  assert!(requests[0].contains("/runs?limit=500 HTTP/1.1"), "{:?}", requests);
  assert!(
    requests[1].contains("/runs?limit=500&cursor=cursor%20%2F%20%2B HTTP/1.1"),
    "{:?}",
    requests
  );
  assert!(
    requests.iter().all(|request| request.contains(&format!("Authorization: Bearer {token}"))),
    "{:?}",
    requests
  );
}

#[test]
fn no_token_allows_release_to_reach_its_existing_preflight() {
  assert_no_token_allows_entry_point("release.sh");
}

#[test]
fn no_token_allows_switch_to_reach_its_existing_preflight() {
  assert_no_token_allows_entry_point("switch-server.sh");
}

fn assert_no_token_allows_entry_point(script: &str) {
  let world = World::new();
  let run = world.run(script, &world.env_for(0, None));

  let output = format!("{}{}", run.stdout, run.stderr);
  assert!(!output.contains("prompts/master.md (release executor sentence)"), "{}", run.describe());
  assert!(world.has_side_effects(), "{}", run.describe());
}

#[test]
fn malformed_token_payload_refuses_before_the_server_or_side_effects() {
  let world = World::new();

  let run = world.run("release.sh", &world.env_for(0, Some("not/base64.payload")));

  let output = format!("{}{}", run.stdout, run.stderr);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(output.contains("payload is not valid base64url"), "{}", run.describe());
  assert!(output.contains("prompts/master.md (release executor sentence)"), "{}", run.describe());
  assert!(output.contains("prompts/worker.md (script-run task rule)"), "{}", run.describe());
  assert!(!world.has_side_effects(), "{}", run.describe());
}

#[test]
fn non_json_token_payload_refuses_with_its_cause() {
  let world = World::new();
  let payload = charliebot_core::run_token::b64url_encode(b"not json");
  let token = format!("{payload}.signature");

  let run = world.run("release.sh", &world.env_for(0, Some(&token)));

  let output = format!("{}{}", run.stdout, run.stderr);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(output.contains("payload is not a JSON object"), "{}", run.describe());
  assert!(output.contains("prompts/master.md (release executor sentence)"), "{}", run.describe());
  assert!(!world.has_side_effects(), "{}", run.describe());
}

#[test]
fn non_200_runs_response_refuses_with_its_status() {
  let world = World::new();
  let token = token(MANAGER_SESSION, MANAGER_RUN, "manager");
  let server = FakeServer::start(vec![Reply { status: 503, body: "{}".into() }]);

  let run = world.run("release.sh", &world.env_for(server.port, Some(&token)));

  let output = format!("{}{}", run.stdout, run.stderr);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(output.contains("HTTP 503"), "{}", run.describe());
  assert!(output.contains("prompts/master.md (release executor sentence)"), "{}", run.describe());
  assert!(!world.has_side_effects(), "{}", run.describe());
  assert_eq!(server.finish().len(), 1, "{}", run.describe());
}

#[test]
fn missing_run_refuses_after_the_last_runs_page() {
  let world = World::new();
  let token = token(MANAGER_SESSION, MANAGER_RUN, "manager");
  let server = FakeServer::start(vec![runs_page(json!([]), Value::Null)]);

  let run = world.run("release.sh", &world.env_for(server.port, Some(&token)));

  let output = format!("{}{}", run.stdout, run.stderr);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(output.contains("run manager-run was not found"), "{}", run.describe());
  assert!(output.contains("prompts/master.md (release executor sentence)"), "{}", run.describe());
  assert!(!world.has_side_effects(), "{}", run.describe());
  assert_eq!(server.finish().len(), 1, "{}", run.describe());
}
