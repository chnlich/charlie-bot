//! On a real server, each kind of change reaches its row: `charliebot state check` finds no difference soon after the
//! last one. The kill, fault and server-driven checks keep the same contract under a SIGKILL, a locked or full
//! database, and the changes a session's own events make.

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_services::test_home;
use charliebot_shell_harness::{built_binary, repo_root};
use rusqlite::{Connection, OpenFlags};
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

/// Whether `run` was stopped before its launch: its stop request is durable and it never recorded a
/// process. Dispatch skips such a queued run and the launch decision withholds it, so its `ended_at`
/// stays empty for good.
fn stopped_before_launch(run: &Value) -> bool {
  run["state"] == "stopped" && run["pid"].is_null() && run["started_at"].is_null()
}

fn ended(runs: &[Value]) -> bool {
  !runs.is_empty()
    && runs.iter().all(|run| !run["ended_at"].is_null() || stopped_before_launch(run))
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

/// The config the state-row checks run: one `charlie-code` backend whose stand-in answers at once.
fn code_config(port: u16, home: &Path) -> String {
  code_config_with(port, home, "")
}

/// [`code_config`] with `extra` options added to `backends.options`, for a check that needs a second backend.
fn code_config_with(port: u16, home: &Path, extra: &str) -> String {
  let body = format!(
    "server:\n  host: 127.0.0.1\n  port: {port}\n  session_memory_max_mb: 0\n  session_swap_max_mb: 0\n  \
       session_tasks_max: 0\n  min_free_disk_gib: 0\n  enable_local_work_guard: false\nbackends:\n  options:\n    \
       - id: clc-synthetic\n      label: Synthetic\n      type: charlie-code\n      model: synthetic-model\n      \
       api_base: http://127.0.0.1:9/v1{extra}\n  calls:\n    probe: clc-synthetic\n    new_session: clc-synthetic\n"
  );
  test_home::config_with_workspace(home, &body)
}

/// The extra backend option the server-driven check delegates to: a pay-as-you-go codex needs no login, so its pool
/// member stays selectable on a mock home.
const CODEX_OPTION: &str = "\n    - id: codex-synthetic\n      label: Synthetic Codex\n      type: codex\n      billing: payg\n      model: synthetic-model";

/// The stand-in `codex` CLI: reads the turn's input, then answers one completed turn.
const FAKE_CODEX: &str = "#!/usr/bin/env bash\ncat > /dev/null\n\
  printf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"synthetic-thread\"}'\n\
  printf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"id\":\"item-1\",\"type\":\"agent_message\",\"text\":\"synthetic answer\"}}'\n\
  printf '%s\\n' '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'\n";

/// A mock home with the `charlie-code` stand-in on PATH and a root the server runs under.
struct MockHome {
  root: tempfile::TempDir,
  home: PathBuf,
  path: String,
}

fn mock_home() -> MockHome {
  let root = tempfile::tempdir().expect("a root");
  let home = root.path().join("home");
  let bin = root.path().join("bin");
  fs::create_dir_all(&home).expect("the home");
  fs::create_dir_all(&bin).expect("the stand-in directory");
  let model = bin.join("charlie-code");
  fs::write(&model, MODEL).expect("the stand-in");
  fs::set_permissions(&model, fs::Permissions::from_mode(0o755)).expect("the stand-in runs");
  let path = format!("{}:/usr/bin:/bin", bin.display());
  MockHome { root, home, path }
}

/// A server on `mock`'s home, logging to `name` in the root. `env` adds variables past the mock PATH.
fn start_code_server(mock: &MockHome, name: &str, env: &[(&str, &str)]) -> Server {
  start_code_server_with_limit(mock, name, env, None)
}

/// [`start_code_server`] on a config that also offers [`CODEX_OPTION`], for a check whose delegations need a
/// selectable backend.
fn start_code_server_with_codex(mock: &MockHome, name: &str) -> Server {
  let log = mock.root.path().join(name);
  let env = [("PATH", mock.path.as_str())];
  Server::start_with_config(
    mock.root.path(),
    &mock.home,
    &log,
    &built_binary("charliebot-server"),
    &repo_root(),
    &env,
    |port| code_config_with(port, &mock.home, CODEX_OPTION),
  )
}

/// [`start_code_server`] with the child's file-size limit set when `limit` is given.
fn start_code_server_with_limit(
  mock: &MockHome,
  name: &str,
  env: &[(&str, &str)],
  limit: Option<u64>,
) -> Server {
  let log = mock.root.path().join(name);
  let mut full_env = vec![("PATH", mock.path.as_str())];
  full_env.extend_from_slice(env);
  let config = |port| code_config(port, &mock.home);
  match limit {
    Some(limit) => Server::start_with_config_and_file_size_limit(
      mock.root.path(),
      &mock.home,
      &log,
      &built_binary("charliebot-server"),
      &repo_root(),
      &full_env,
      config,
      limit,
    ),
    None => Server::start_with_config(
      mock.root.path(),
      &mock.home,
      &log,
      &built_binary("charliebot-server"),
      &repo_root(),
      &full_env,
      config,
    ),
  }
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
  assert_rows_follow_within(home, Duration::from_secs(2));
}

/// The check passes within `within` of the call.
fn assert_rows_follow_within(home: &Path, within: Duration) {
  let deadline = Instant::now() + within;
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

/// The one check after each server start: `charliebot state check` exits 0 once the rows match the files again. A
/// later change adds its own checks to this function.
fn after_start(home: &Path, seed: u64) {
  let deadline = Instant::now() + Duration::from_secs(20);
  loop {
    let output = state_check(home);
    if output.status.success() {
      return;
    }
    assert!(
      Instant::now() < deadline,
      "seed {seed}: state check after a start: {}{}",
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
    thread::sleep(Duration::from_millis(100));
  }
}

#[test]
#[ignore = "integration"]
fn each_change_reaches_its_row() {
  let mock = mock_home();
  let server = start_code_server(&mock, "server.log", &[]);
  lifecycle(&server, &mock.home, 0, true);
  assert_rows_follow(&mock.home);
  thread::scope(|scope| {
    for n in 1..=50 {
      let (server, home) = (&server, &mock.home);
      scope.spawn(move || lifecycle(server, home, n, false));
    }
  });
  assert_rows_follow(&mock.home);
}

/// The kill test's default rounds; `CHARLIEBOT_STATE_KILL_ROUNDS` raises it to 30 or more.
const KILL_ROUNDS: usize = 6;

/// The file-size limit the full-disk check gives the server: under what the state database's write-ahead log needs
/// for the check's commits, over what every session file stays.
const DISK_LIMIT: u64 = 128 * 1024;

/// How long the locked-database check holds the write lock: past the database's 30-second busy wait, so the server's
/// writes fail and then catch up after the release.
const LOCK_HOLD: Duration = Duration::from_secs(35);

/// The seed of one kill-test run: `CHARLIEBOT_STATE_KILL_SEED` when set, else the clock and pid.
fn kill_seed() -> u64 {
  if let Ok(seed) = std::env::var("CHARLIEBOT_STATE_KILL_SEED") {
    return seed.parse().expect("CHARLIEBOT_STATE_KILL_SEED is a number");
  }
  let nanos = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .expect("the clock is set")
    .as_nanos() as u64;
  nanos ^ (u64::from(std::process::id()) << 32)
}

/// A small deterministic generator for the kill points.
struct Rng(u64);

impl Rng {
  fn next(&mut self) -> u64 {
    let mut x = self.0;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    self.0 = x;
    x.wrapping_mul(0x2545F4914F6CDD1D)
  }

  fn below(&mut self, bound: u64) -> u64 {
    self.next() % bound
  }
}

/// A request that answers `None` instead of panicking when the server is down or slow, for the load thread whose
/// server may be killed at any moment.
fn try_request(
  server: &Server,
  method: &str,
  path: &str,
  body: Option<&Value>,
) -> Option<(u16, Value)> {
  let text = body.map(Value::to_string).unwrap_or_default();
  let mut stream = TcpStream::connect(("127.0.0.1", server.port())).ok()?;
  stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
  write!(
    stream,
    "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
    text.len()
  )
  .ok()?;
  let mut response = String::new();
  stream.read_to_string(&mut response).ok()?;
  let (head, body) = response.split_once("\r\n\r\n")?;
  let status = head.split_whitespace().nth(1)?.parse().ok()?;
  Some((status, serde_json::from_str(body).unwrap_or_else(|_| json!(body))))
}

/// [`try_request`] against a bare port, for the load thread that outlives one server process.
fn try_port(port: u16, method: &str, path: &str, body: Option<&Value>) -> Option<(u16, Value)> {
  let text = body.map(Value::to_string).unwrap_or_default();
  let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
  stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
  write!(
    stream,
    "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
    text.len()
  )
  .ok()?;
  let mut response = String::new();
  stream.read_to_string(&mut response).ok()?;
  let (head, body) = response.split_once("\r\n\r\n")?;
  let status = head.split_whitespace().nth(1)?.parse().ok()?;
  Some((status, serde_json::from_str(body).unwrap_or_else(|_| json!(body))))
}

/// The session ids the load thread works on, oldest first.
type Pool = Mutex<Vec<String>>;

/// One step of the mixed load: create, send, rename, archive and unarchive, delete, or cancel, on the port the
/// current server holds. Every step tolerates the server being down.
fn load_step(port: &AtomicUsize, pool: &Pool, seq: &AtomicUsize) {
  let port = port.load(Ordering::Relaxed) as u16;
  let n = seq.fetch_add(1, Ordering::Relaxed);
  let target = |pool: &Pool| -> Option<String> {
    let pool = pool.lock().expect("the pool");
    (!pool.is_empty()).then(|| pool[n % pool.len()].clone())
  };
  match n % 6 {
    0 => {
      if let Some((status, answer)) =
        try_port(port, "POST", "/api/sessions/", Some(&json!({"name": format!("load {n}")})))
        && status < 300
        && let Some(id) = answer["id"].as_str()
      {
        let mut pool = pool.lock().expect("the pool");
        if pool.len() >= 12 {
          pool.remove(0);
        }
        pool.push(id.to_string());
      }
    }
    1 => {
      let id = target(pool);
      let Some(id) = id else { return };
      let _ = try_port(
        port,
        "POST",
        &format!("/api/chat/{id}/message"),
        Some(&json!({"content": format!("load {n}"), "request_id": format!("l{n}")})),
      );
    }
    2 => {
      if let Some(id) = target(pool) {
        let _ = try_port(
          port,
          "PATCH",
          &format!("/api/sessions/{id}"),
          Some(&json!({"name": format!("load {n} renamed")})),
        );
      }
    }
    3 => {
      if let Some(id) = target(pool) {
        let _ = try_port(
          port,
          "POST",
          &format!("/api/sessions/{id}/archive"),
          Some(&json!({"request_id": format!("a{n}")})),
        );
        let _ = try_port(port, "POST", &format!("/api/sessions/{id}/unarchive"), Some(&json!({})));
      }
    }
    4 => {
      let id = pool.lock().expect("the pool").first().cloned();
      if let Some(id) = id {
        let deleted =
          try_port(port, "DELETE", &format!("/api/sessions/{id}/permanent"), Some(&json!({})));
        if deleted.is_some_and(|(status, _)| status < 300) {
          pool.lock().expect("the pool").retain(|kept| kept != &id);
        }
      }
    }
    _ => {
      if let Some(id) = target(pool) {
        let _ = try_port(
          port,
          "POST",
          &format!("/api/sessions/{id}/cancel"),
          Some(&json!({"request_id": format!("c{n}"), "reason": "load step"})),
        );
      }
    }
  }
}

/// Kill the server right after a run of a fresh session is registered: the record exists before its launch ends.
fn kill_after_run_registered(server: &mut Server) {
  let id = create(server, &json!({"name": "kill run"}));
  call(
    server,
    "POST",
    &format!("/api/chat/{id}/message"),
    &json!({"content": "a made-up request", "request_id": "kill-run"}),
  );
  let deadline = Instant::now() + Duration::from_secs(15);
  loop {
    if let Some((200, answer)) =
      try_request(server, "GET", &format!("/api/sessions/{id}/runs"), None)
      && answer
        .as_array()
        .or_else(|| answer["runs"].as_array())
        .or_else(|| answer["items"].as_array())
        .is_some_and(|runs| !runs.is_empty())
    {
      break;
    }
    assert!(Instant::now() < deadline, "the kill run never registered");
    thread::sleep(Duration::from_millis(5));
  }
  server.sigkill();
}

/// Kill the server right after a session's permanent delete returns.
fn kill_after_session_delete(server: &mut Server) {
  let id = create(server, &json!({"name": "kill delete"}));
  call(server, "DELETE", &format!("/api/sessions/{id}/permanent"), &json!({}));
  server.sigkill();
}

/// A server under a mixed load is SIGKILLed at seeded-random moments and started again; `state check` exits 0 after
/// every start. `CHARLIEBOT_STATE_KILL_ROUNDS` raises the rounds (30 or more for the long measurement) and
/// `CHARLIEBOT_STATE_KILL_SEED` fixes the seed; a failure prints the seed and the check's differences.
#[test]
#[ignore = "integration"]
fn a_killed_server_leaves_rows_that_check_clean() {
  let seed = kill_seed();
  let rounds = std::env::var("CHARLIEBOT_STATE_KILL_ROUNDS")
    .ok()
    .and_then(|value| value.parse().ok())
    .unwrap_or(KILL_ROUNDS);
  eprintln!("state kill test: {rounds} rounds, seed {seed}");
  let mut rng = Rng(seed | 1);
  let mock = mock_home();
  let mut server = start_code_server(&mock, "server-0.log", &[]);
  let port = Arc::new(AtomicUsize::new(usize::from(server.port())));
  let stop = Arc::new(AtomicBool::new(false));
  let pool = Arc::new(Pool::new(Vec::new()));
  let seq = Arc::new(AtomicUsize::new(0));
  let load = {
    let (port, stop, pool, seq) =
      (Arc::clone(&port), Arc::clone(&stop), Arc::clone(&pool), Arc::clone(&seq));
    thread::spawn(move || {
      let mut failures = 0u32;
      while !stop.load(Ordering::Relaxed) {
        load_step(&port, &pool, &seq);
        // A killed server answers nothing until the next start; wait out the gap instead of spinning.
        failures = if port.load(Ordering::Relaxed) == 0 { failures + 1 } else { 0 };
        thread::sleep(Duration::from_millis(if failures > 0 { 200 } else { 20 }));
      }
    })
  };
  for round in 0..rounds {
    match round {
      // The first two kills land on the two named points; the rest pick a random moment in the load.
      0 => kill_after_run_registered(&mut server),
      1 => kill_after_session_delete(&mut server),
      _ => {
        thread::sleep(Duration::from_millis(rng.below(900)));
        server.sigkill();
      }
    }
    drop(server);
    port.store(0, Ordering::Relaxed);
    server = start_code_server(&mock, &format!("server-{}.log", round + 1), &[]);
    port.store(usize::from(server.port()), Ordering::Relaxed);
    after_start(&mock.home, seed);
  }
  stop.store(true, Ordering::Relaxed);
  load.join().expect("the load thread ends");
  assert_rows_follow(&mock.home);
}

/// With the state database's write lock held by another process past the server's busy wait, sends, launches and
/// closes succeed as fast as with a working database, and the rows catch up once the lock goes.
#[test]
#[ignore = "integration"]
fn a_locked_state_database_does_not_slow_the_server() {
  let mock = mock_home();
  let server = start_code_server(&mock, "server.log", &[]);
  // Warm the database: one change, its row, then the check clean.
  let warm = create(&server, &json!({"name": "warm"}));
  call(
    &server,
    "POST",
    &format!("/api/chat/{warm}/message"),
    &json!({"content": "warm up", "request_id": "warm"}),
  );
  runs_when(&server, &warm, ended);
  assert_rows_follow(&mock.home);
  let db = mock.home.join("state.sqlite3");
  assert!(db.is_file(), "the warm-up wrote the state database");

  let holder = Connection::open(&db).expect("the state database opens for the lock");
  holder.execute_batch("BEGIN IMMEDIATE").expect("the write lock is held");
  // Each operation must finish well under the database's busy wait; a request that read the database would stall.
  let bound = Duration::from_secs(10);
  let timed = |what: &str, start: Instant| {
    assert!(
      start.elapsed() < bound,
      "{what} took {:?} with the database locked, over {bound:?}",
      start.elapsed()
    );
  };
  let mut start = Instant::now();
  let sent = create(&server, &json!({"name": "locked send"}));
  timed("create", start);
  start = Instant::now();
  call(
    &server,
    "POST",
    &format!("/api/chat/{sent}/message"),
    &json!({"content": "under the lock", "request_id": "locked-send"}),
  );
  runs_when(&server, &sent, ended);
  timed("send and run", start);
  start = Instant::now();
  call(
    &server,
    "POST",
    &format!("/api/sessions/{sent}/cancel"),
    &json!({"request_id": "locked-close", "reason": "the check is done"}),
  );
  timed("close", start);
  start = Instant::now();
  let gone = create(&server, &json!({"name": "locked delete"}));
  call(&server, "DELETE", &format!("/api/sessions/{gone}/permanent"), &json!({}));
  timed("delete", start);

  // Past the busy wait the server's writes fail; the notes wait for the lock's release.
  thread::sleep(LOCK_HOLD);
  holder.execute_batch("ROLLBACK").expect("the lock is released");
  drop(holder);
  assert_rows_follow_within(&mock.home, Duration::from_secs(30));
}

/// Lifts the file-size limit the full-disk server runs under, so its writes can grow files again.
fn lift_file_size_limit(pid: u32) {
  let output = Command::new("prlimit")
    .args(["--pid", &pid.to_string(), "--fsize=unlimited:unlimited"])
    .output()
    .expect("prlimit runs");
  assert!(
    output.status.success(),
    "prlimit --pid {pid} --fsize=unlimited:unlimited: {}",
    String::from_utf8_lossy(&output.stderr)
  );
}

/// With the disk full for the server's files, sends, launches and closes succeed as fast as with a working database,
/// the state database reports its fault, and the rows catch up once the limit lifts.
#[test]
#[ignore = "integration"]
fn a_full_disk_does_not_slow_the_server_and_rows_catch_up() {
  let mock = mock_home();
  // Warm the database without the limit, then kill: the restart under the limit finds it grown partway.
  let mut warm = start_code_server(&mock, "server-warm.log", &[]);
  let id = create(&warm, &json!({"name": "warm disk"}));
  call(
    &warm,
    "POST",
    &format!("/api/chat/{id}/message"),
    &json!({"content": "warm the database", "request_id": "warm-disk"}),
  );
  runs_when(&warm, &id, ended);
  assert_rows_follow(&mock.home);
  warm.sigkill();
  drop(warm);

  let server = start_code_server_with_limit(&mock, "server-full.log", &[], Some(DISK_LIMIT));
  // The limit reached the process: its own view of RLIMIT_FSIZE shows the soft bound.
  let limits = Command::new("prlimit")
    .args(["--pid", &server.pid().to_string(), "--fsize"])
    .output()
    .expect("prlimit runs");
  assert!(
    String::from_utf8_lossy(&limits.stdout).contains(&DISK_LIMIT.to_string()),
    "the server's file-size limit is not {DISK_LIMIT}: {}",
    String::from_utf8_lossy(&limits.stdout)
  );
  let log = mock.root.path().join("server-full.log");
  // Each send, launch and close must finish well under the database's busy wait; a request that wrote the database
  // would stall on it or fail with it.
  let bound = Duration::from_secs(10);
  for n in 0..12 {
    let start = Instant::now();
    let id = create(&server, &json!({"name": format!("full {n}")}));
    call(
      &server,
      "POST",
      &format!("/api/chat/{id}/message"),
      &json!({"content": format!("under the full disk {n}"), "request_id": format!("full-{n}")}),
    );
    runs_when(&server, &id, ended);
    call(
      &server,
      "POST",
      &format!("/api/sessions/{id}/cancel"),
      &json!({"request_id": format!("full-close-{n}"), "reason": "the check is done"}),
    );
    assert!(
      start.elapsed() < bound,
      "send {n} under the full disk took {:?}, over {bound:?}",
      start.elapsed()
    );
  }
  // The database's writes hit the limit and the fault path reports it. A commit that still fits applies, and an
  // applied write re-arms the once-per-fault report, so the log can hold more than one `state_db_fault` line;
  // any one is the durable sign the fault reached the report path.
  let deadline = Instant::now() + Duration::from_secs(15);
  loop {
    let reports = fs::read_to_string(&log)
      .unwrap_or_default()
      .lines()
      .filter(|line| line.contains("state_db_fault"))
      .count();
    if reports >= 1 {
      break;
    }
    let sizes = ["state.sqlite3", "state.sqlite3-wal", "state.sqlite3-shm"]
      .iter()
      .map(|name| {
        format!("{name}={}", fs::metadata(mock.home.join(name)).map(|meta| meta.len()).unwrap_or(0))
      })
      .collect::<Vec<_>>()
      .join(" ");
    assert!(
      Instant::now() < deadline,
      "the state database reported its fault {reports} times ({sizes}):\n{}",
      fs::read_to_string(&log).unwrap_or_default()
    );
    thread::sleep(Duration::from_millis(100));
  }

  lift_file_size_limit(server.pid());
  assert_rows_follow_within(&mock.home, Duration::from_secs(30));
}

/// A request that also sends the access key, for the homes whose credentials turn the API's auth gate on.
fn keyed_request(
  server: &Server,
  method: &str,
  path: &str,
  body: Option<&Value>,
  key: &str,
) -> (u16, Value) {
  let text = body.map(Value::to_string).unwrap_or_default();
  let mut stream = TcpStream::connect(("127.0.0.1", server.port())).expect("the server accepts");
  stream.set_read_timeout(Some(Duration::from_secs(60))).expect("a read timeout");
  write!(
    stream,
    "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
    text.len()
  )
  .expect("the request is sent");
  let mut response = String::new();
  stream.read_to_string(&mut response).expect("the response is read");
  let (head, body) = response.split_once("\r\n\r\n").expect("a head");
  let status = head.split_whitespace().nth(1).expect("a code").parse().expect("a number");
  (status, serde_json::from_str(body).unwrap_or_else(|_| json!(body)))
}

/// [`call`] with the access key.
fn keyed_call(server: &Server, method: &str, path: &str, body: &Value, key: &str) -> Value {
  let (status, answer) = keyed_request(server, method, path, Some(body), key);
  assert!(status < 300, "{method} {path}: {status} {answer}");
  answer
}

/// [`create`] with the access key.
fn keyed_create(server: &Server, body: &Value, key: &str) -> String {
  keyed_call(server, "POST", "/api/sessions/", body, key)["id"].as_str().expect("an id").to_string()
}

/// [`runs_when`] with the access key.
fn keyed_runs_when(
  server: &Server,
  id: &str,
  done: impl Fn(&[Value]) -> bool,
  key: &str,
) -> Vec<Value> {
  let deadline = Instant::now() + Duration::from_secs(30);
  loop {
    let (status, answer) =
      keyed_request(server, "GET", &format!("/api/sessions/{id}/runs"), None, key);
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

/// Polls the session's runs until one holds a `held_since` stamp, and returns it.
fn held_run(server: &Server, session: &str, key: &str) -> Value {
  let deadline = Instant::now() + Duration::from_secs(30);
  loop {
    let (status, answer) =
      keyed_request(server, "GET", &format!("/api/sessions/{session}/runs"), None, key);
    assert_eq!(status, 200, "{answer}");
    let runs = answer
      .as_array()
      .or_else(|| answer["runs"].as_array())
      .or_else(|| answer["items"].as_array())
      .cloned()
      .unwrap_or_default();
    if let Some(run) = runs.iter().find(|run| !run["held_since"].is_null()) {
      return run.clone();
    }
    assert!(Instant::now() < deadline, "no run of {session} was held: {runs:?}");
    thread::sleep(Duration::from_millis(100));
  }
}

/// The facts and doc of session `id`'s row in the state database.
fn session_row(home: &Path, id: &str) -> (Value, Value) {
  let db =
    Connection::open_with_flags(home.join("state.sqlite3"), OpenFlags::SQLITE_OPEN_READ_ONLY)
      .expect("the state database reads");
  db.query_row("SELECT facts, doc FROM session WHERE id = ?1", [id], |row| {
    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
  })
  .map(|(facts, doc)| {
    (
      serde_json::from_str(&facts).expect("the facts are JSON"),
      serde_json::from_str(&doc).expect("the doc is JSON"),
    )
  })
  .unwrap_or_else(|error| panic!("the row of {id}: {error}"))
}

/// The changes a running server makes beyond the lifecycle: a withheld launch whose prompt document goes missing and
/// comes back, a page handover with the user's answer after it, and the archive recycle a scheduled wake runs. Each
/// reaches its row, and `state check` stays clean.
#[test]
#[ignore = "integration"]
fn server_driven_changes_reach_their_rows() {
  const ACCESS_KEY: &str = "state-rows-access-key";
  let mock = mock_home();
  // The credentials the internal routes read, the bound session the recycle task wakes, and the task itself.
  fs::write(
    mock.home.join("credentials.yaml"),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("the credentials are written");
  let bound = "sess-recycle-bound";
  let session_dir = mock.home.join("sessions").join(bound);
  fs::create_dir_all(session_dir.join("data")).expect("the bound session directory");
  fs::write(
    session_dir.join("metadata.json"),
    json!({
      "id": bound,
      "name": "recycle bound",
      "profile": "manager",
      "backend": "clc-synthetic",
      "schema_version": 2,
      "created_at": "2020-01-01T00:00:00Z",
      "updated_at": "2020-01-01T00:00:00Z",
      "cc_session_id": "synthetic-cc-session",
      "cc_session_started_at": "2020-01-04T01:00:00Z",
    })
    .to_string(),
  )
  .expect("the bound session metadata is written");
  fs::write(
    session_dir.join("data/chat_events.jsonl"),
    concat!(
      "{\"id\": \"old-created\", \"type\": \"task_created\", \"timestamp\": \"2020-01-01T00:00:00Z\"}\n",
      "{\"id\": \"old-message\", \"type\": \"user\", \"content\": \"synthetic old words\", ",
      "\"actor\": \"user\", \"timestamp\": \"2020-01-02T00:00:00Z\"}\n",
    ),
  )
  .expect("the bound session's old events are written");
  let cron_dir = mock.home.join("config.d/cron.d");
  fs::create_dir_all(&cron_dir).expect("the cron directory is created");
  let prompt = mock.home.join("recycle-prompt.md");
  fs::write(&prompt, "Run the recycle probe.\n").expect("the cron prompt is written");
  fs::write(
    cron_dir.join("recycle-probe.yaml"),
    format!(
      "cron: \"0 0 1 1 *\"\nsession_id: {bound}\nmode: master\nprompt_file: \"{}\"\n",
      prompt.display()
    ),
  )
  .expect("the cron task is written");

  // The delegated runs launch the selectable codex option through its stand-in.
  let codex = mock.root.path().join("bin").join("codex");
  fs::write(&codex, FAKE_CODEX).expect("the codex stand-in is written");
  fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).expect("the codex stand-in runs");

  let server = start_code_server_with_codex(&mock, "server.log");

  // A withheld launch: the manager's subtree rule is stored, then its body goes missing, so the delegated worker's
  // launch cannot read its prompt document and the run is held.
  let manager = keyed_create(
    &server,
    &json!({"name": "driver", "profile": "manager", "request_id": "driver-create"}),
    ACCESS_KEY,
  );
  keyed_call(
    &server,
    "PATCH",
    &format!("/api/sessions/{manager}"),
    &json!({"subtree_prompt": "synthetic subtree rule"}),
    ACCESS_KEY,
  );
  let bodies = mock.home.join("prompt_bodies");
  let body_files: Vec<PathBuf> = fs::read_dir(&bodies)
    .expect("the prompt bodies directory")
    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
    .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
    .collect();
  assert_eq!(body_files.len(), 1, "the subtree rule stored one body: {body_files:?}");
  let body_path = body_files[0].clone();
  let body_text = fs::read_to_string(&body_path).expect("the body reads");
  fs::remove_file(&body_path).expect("the body goes missing");
  let delegated = keyed_call(
    &server,
    "POST",
    "/api/internal/delegate",
    &json!({
      "session_id": manager,
      "description": "synthetic verify\n\n## Expected Outputs\n- (none)\n",
      "task_type": "verify",
      "repo_path": null,
      "base_branch": null,
      "backend": "codex-synthetic",
      "request_id": "withheld-1",
    }),
    ACCESS_KEY,
  );
  let child = delegated["session_id"].as_str().expect("the child's id").to_string();
  let held = held_run(&server, &child, ACCESS_KEY);
  assert!(held["held_since"].is_string(), "{held}");

  // The document reads again; the next worker launch revisits the held run and it completes.
  fs::write(&body_path, body_text).expect("the body is restored");
  let delegated = keyed_call(
    &server,
    "POST",
    "/api/internal/delegate",
    &json!({
      "session_id": manager,
      "description": "synthetic verify two\n\n## Expected Outputs\n- (none)\n",
      "task_type": "verify",
      "repo_path": null,
      "base_branch": null,
      "backend": "codex-synthetic",
      "request_id": "withheld-2",
    }),
    ACCESS_KEY,
  );
  let second = delegated["session_id"].as_str().expect("the second child's id").to_string();
  keyed_runs_when(&server, &child, ended, ACCESS_KEY);
  keyed_runs_when(&server, &second, ended, ACCESS_KEY);

  // A page handover, then the user's own words after it. The children's results wake the manager, whose run appends to
  // its history; the server answers 409 to a reply checked across such an append and asks for a retry.
  let reply = json!({
    "session_id": manager,
    "text": "The plan is at https://docs.google.com/document/d/synthetic-plan/edit",
  });
  let deadline = Instant::now() + Duration::from_secs(30);
  loop {
    let (status, answer) =
      keyed_request(&server, "POST", "/api/internal/web/reply", Some(&reply), ACCESS_KEY);
    if status < 300 {
      break;
    }
    assert!(status == 409 && Instant::now() < deadline, "the page reply: {status} {answer}");
    thread::sleep(Duration::from_millis(100));
  }
  keyed_call(
    &server,
    "POST",
    &format!("/api/chat/{manager}/message"),
    &json!({"content": "looks good, ship it", "request_id": "after-page"}),
    ACCESS_KEY,
  );
  keyed_runs_when(&server, &manager, ended, ACCESS_KEY);

  // The archive recycle: the bound session's scheduled wake finds its native anchor older than the last Saturday
  // boundary, clears it, and moves the old events into the archive. A fire missed before the server started runs at
  // its first scheduler pass, so the archive may already stand; the fire below asks for it directly.
  keyed_call(&server, "POST", "/api/cron/tasks/recycle-probe/run", &json!({}), ACCESS_KEY);
  let archives = session_dir.join("data/archives");
  let deadline = Instant::now() + Duration::from_secs(30);
  loop {
    let found =
      fs::read_dir(&archives).ok().into_iter().flatten().filter_map(|entry| entry.ok()).any(
        |entry| {
          entry.path().extension().is_some_and(|ext| ext == "jsonl")
            && fs::read_to_string(entry.path()).is_ok_and(|text| text.contains("old-created"))
        },
      );
    if found {
      break;
    }
    assert!(Instant::now() < deadline, "the recycle never archived the old events");
    thread::sleep(Duration::from_millis(200));
  }
  let live =
    fs::read_to_string(session_dir.join("data/chat_events.jsonl")).expect("the live log reads");
  assert!(!live.contains("old-created"), "the archived event left the live log");

  assert_rows_follow(&mock.home);
  let (facts, _) = session_row(&mock.home, &manager);
  assert_eq!(facts["page_handed_over"], json!(true), "{facts}");
  assert_eq!(facts["user_spoke_after_page"], json!(true), "{facts}");
  let (_, bound_doc) = session_row(&mock.home, bound);
  assert!(
    bound_doc["archive_offset"].as_i64().is_some_and(|offset| offset >= 2),
    "the recycle advanced the archive offset: {bound_doc}"
  );
}
