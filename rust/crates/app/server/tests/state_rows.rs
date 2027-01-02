//! On a real server, each kind of change reaches its row: `charliebot state check` finds no difference soon after the
//! last one. The kill, fault and server-driven checks keep the same contract under a SIGKILL, a locked or full
//! database, and the changes a session's own events make.

#[allow(dead_code)] // Each check uses part of the shared server module.
mod support;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::event_types;
use charliebot_services::test_home;
use charliebot_shell_harness::{built_binary, repo_root};
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use support::Server;

/// The access key every home holds and every request sends: it signs each run's token and opens the API's gate.
const ACCESS_KEY: &str = "state-rows-access-key";

/// A model turn: it fails on the `state-rows-fail` marker in its task file, sleeps a random short time so a kill
/// meets live runs, answers at once otherwise, or runs long while the home holds `slow`, so a stop has a run to stop.
const MODEL: &str = r#"#!/usr/bin/env bash
task=""
prev=""
for arg in "$@"; do [[ "$prev" == "--task-file" ]] && task="$arg"; prev="$arg"; done
if [[ -n "$task" && -f "$task" ]] && [[ "$(<"$task")" == *state-rows-fail* ]]; then
  printf '%s\n' '{"type":"error","message":"synthetic stand-in failure"}'
  exit 1
fi
[[ -e $CHARLIEBOT_HOME/slow ]] && exec sleep 40
sleep $((RANDOM % 2))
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
    "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {ACCESS_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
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

/// Every run ended with the success outcome: a run that should launch never fails, so a launch error or a stand-in
/// failure here is a defect the check must see.
fn assert_succeeded(runs: &[Value]) {
  for run in runs {
    assert_eq!(run["state"].as_str(), Some("success"), "a run did not succeed: {run}");
  }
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
  assert_succeeded(&runs_when(server, &child, ended));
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

/// A mock home with the `charlie-code` stand-in on PATH, the access key its runs sign with, and a root the server
/// runs under.
struct MockHome {
  root: tempfile::TempDir,
  home: PathBuf,
  path: String,
  /// The stand-in's path: a live agent's command line carries it.
  agent: PathBuf,
}

fn mock_home() -> MockHome {
  let root = tempfile::tempdir().expect("a root");
  let home = root.path().join("home");
  let bin = root.path().join("bin");
  fs::create_dir_all(&home).expect("the home");
  fs::create_dir_all(&bin).expect("the stand-in directory");
  // Without the key no run launches: the launch fails at run-token signing before the stand-in ever starts.
  fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
    .expect("the credentials are written");
  let model = bin.join("charlie-code");
  fs::write(&model, MODEL).expect("the stand-in");
  fs::set_permissions(&model, fs::Permissions::from_mode(0o755)).expect("the stand-in runs");
  let path = format!("{}:/usr/bin:/bin", bin.display());
  MockHome { root, home, path, agent: model }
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

/// The `waiting=<n>` count of a `state check` summary line: the sessions whose message rows are owed.
fn check_waiting(output: &Output) -> usize {
  let text = String::from_utf8_lossy(&output.stdout);
  text
    .lines()
    .last()
    .and_then(|line| line.split_whitespace().find_map(|word| word.strip_prefix("waiting=")))
    .and_then(|count| count.parse().ok())
    .unwrap_or_else(|| panic!("no waiting count in the check output:\n{text}"))
}

/// Wait for the start comparison to finish: `state_sync_complete` lands in the server's log.
fn await_state_sync(log: &Path) {
  let deadline = Instant::now() + Duration::from_secs(60);
  loop {
    if fs::read_to_string(log)
      .unwrap_or_default()
      .lines()
      .any(|line| line.contains("state_sync_complete"))
    {
      return;
    }
    assert!(Instant::now() < deadline, "the start comparison never ended in {}", log.display());
    thread::sleep(Duration::from_millis(100));
  }
}

/// The ids of `id`'s message rows that wait unheld, in log order — the pending read's answer.
fn waiting_message_ids(home: &Path, id: &str) -> Vec<String> {
  let db =
    Connection::open_with_flags(home.join("state.sqlite3"), OpenFlags::SQLITE_OPEN_READ_ONLY)
      .expect("the state database reads");
  db.prepare(
    "SELECT id FROM message WHERE session_id = ?1 AND state = 'waiting' AND run_id IS NULL ORDER BY seq",
  )
  .expect("the waiting rows query prepares")
  .query_map([id], |row| row.get(0))
  .expect("the waiting rows query runs")
  .collect::<rusqlite::Result<Vec<String>>>()
  .expect("the waiting rows read")
}

/// The pending inputs the session's API lists, in order; a gone session lists none.
fn pending_input_ids_ordered(server: &Server, id: &str) -> Vec<String> {
  let (status, answer) =
    request(server, "GET", &format!("/api/sessions/{id}/task-inputs/pending"), None);
  if status == 404 {
    return Vec::new();
  }
  assert_eq!(status, 200, "the pending inputs of {id}: {answer}");
  answer["items"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|item| item["id"].as_str().map(str::to_string))
    .collect()
}

/// Every standing session's waiting-and-unheld message rows equal its pending-inputs read, in the
/// same order: the rows answer what the dispatcher would hand a run.
fn assert_waiting_rows_match_pending(server: &Server, home: &Path) {
  for id in session_ids(home) {
    assert_eq!(
      waiting_message_ids(home, &id),
      pending_input_ids_ordered(server, &id),
      "the waiting rows of {id} differ from its pending inputs"
    );
  }
}

/// `state check` exits 0 with no session owed: every message row set is complete and agrees with
/// the files.
fn assert_check_clean(home: &Path) {
  let output = state_check(home);
  assert!(
    output.status.success(),
    "state check: {}{}",
    String::from_utf8_lossy(&output.stdout),
    String::from_utf8_lossy(&output.stderr)
  );
  assert_eq!(check_waiting(&output), 0, "sessions still owe message rows");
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

/// The one check after each server start: once the start comparison has ended, `charliebot state
/// check` exits 0 — sessions whose message rows are owed count as waiting, never as differences.
fn after_start(home: &Path, seed: u64, log: &Path) {
  await_state_sync(log);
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

/// A stand-in agent process alive under `mock`: a live agent's command line carries the stand-in's own path.
struct AgentProc {
  pid: u32,
  stopped: bool,
  line: String,
}

/// The stand-in agent processes alive under `mock`, one `pid state cmdline` line each.
fn agent_procs(mock: &MockHome) -> Vec<AgentProc> {
  let needle = mock.agent.to_string_lossy().into_owned();
  fs::read_dir("/proc")
    .expect("/proc lists the processes")
    .filter_map(|entry| entry.ok())
    .filter(|entry| entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()))
    .filter_map(|entry| {
      let cmdline = fs::read(entry.path().join("cmdline")).ok()?;
      let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
      if !cmdline.contains(&needle) {
        return None;
      }
      let state = fs::read_to_string(entry.path().join("status"))
        .ok()
        .and_then(|status| {
          status
            .lines()
            .find_map(|line| line.strip_prefix("State:").map(|state| state.trim().to_string()))
        })
        .unwrap_or_default();
      let pid = entry.file_name().to_string_lossy().parse().ok()?;
      Some(AgentProc {
        pid,
        stopped: state.starts_with('T'),
        line: format!("{pid} {state} {cmdline}"),
      })
    })
    .collect()
}

/// The stand-in agent processes alive under `mock`.
fn live_agents(mock: &MockHome) -> usize {
  agent_procs(mock).len()
}

/// The display states that end a run for the kill check. A queued, running, attention or withheld run is still owed
/// an end; a stopped one took its stop before the launch and stays.
const FINAL_RUN_STATES: &[&str] = &["success", "failed", "interrupted", "stopped"];

/// The ids of the home's sessions that still stand: a permanently deleted one leaves no directory.
fn session_ids(home: &Path) -> Vec<String> {
  fs::read_dir(home.join("sessions"))
    .map(|entries| {
      entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.join("metadata.json").is_file())
        .filter_map(|path| path.file_name().and_then(|name| name.to_str()).map(str::to_string))
        .collect()
    })
    .unwrap_or_default()
}

/// Every run row of `id`, following the page cursor. A session deleted mid-scan answers 404 and yields its rows so
/// far.
fn all_runs(server: &Server, id: &str) -> Vec<Value> {
  let mut runs = Vec::new();
  let mut cursor = String::new();
  loop {
    let path = format!(
      "/api/sessions/{id}/runs?limit=500&order=desc{}",
      if cursor.is_empty() { String::new() } else { format!("&cursor={cursor}") }
    );
    let (status, answer) = request(server, "GET", &path, None);
    if status == 404 {
      return runs;
    }
    assert_eq!(status, 200, "{answer}");
    runs.extend(answer["items"].as_array().into_iter().flatten().cloned());
    match answer["next_cursor"].as_str() {
      Some(next) if !next.is_empty() => cursor = next.to_string(),
      _ => return runs,
    }
  }
}

/// Polls until every run of every session stands in a final state, then returns each run-holding session's runs.
fn settled_runs(server: &Server, home: &Path) -> Vec<(String, Vec<Value>)> {
  let deadline = Instant::now() + Duration::from_secs(60);
  loop {
    let mut open = Vec::new();
    let mut settled = Vec::new();
    for id in session_ids(home) {
      let has_runs = fs::read_dir(home.join("sessions").join(&id).join("data/runs"))
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false);
      if !has_runs {
        continue;
      }
      let runs = all_runs(server, &id);
      if runs.iter().all(|run| FINAL_RUN_STATES.contains(&run["state"].as_str().unwrap_or(""))) {
        settled.push((id, runs));
      } else {
        open.push(id);
      }
    }
    if open.is_empty() {
      return settled;
    }
    assert!(Instant::now() < deadline, "runs never settled: {open:?}");
    thread::sleep(Duration::from_millis(300));
  }
}

/// What a session's chat log says about its inputs: every event id, the ids a success or an ack confirmed, the ids a
/// close followed, and whether the task currently stands closed.
struct SessionLog {
  event_ids: HashSet<String>,
  confirmed: HashSet<String>,
  /// A close drops the pending inputs for good: a reopen does not bring them back.
  sealed: HashSet<String>,
  closed: bool,
}

fn session_log(home: &Path, id: &str) -> Option<SessionLog> {
  let text =
    fs::read_to_string(home.join("sessions").join(id).join("data/chat_events.jsonl")).ok()?;
  let mut log = SessionLog {
    event_ids: HashSet::new(),
    confirmed: HashSet::new(),
    sealed: HashSet::new(),
    closed: false,
  };
  for line in text.lines() {
    let Ok(event) = serde_json::from_str::<Value>(line) else { continue };
    if let Some(event_id) = event["id"].as_str() {
      log.event_ids.insert(event_id.to_string());
    }
    let kind = event["type"].as_str().unwrap_or("");
    if kind == event_types::TASK_CLOSED {
      log.closed = true;
      log.sealed.clone_from(&log.event_ids);
    } else if kind == event_types::TASK_REOPENED || kind == event_types::CLONE_START {
      log.closed = false;
    } else if kind == event_types::RUN_FINISHED
      && event["outcome"].as_str() == Some("success")
      && let Some(ids) = event[event_types::INPUT_EVENT_IDS].as_array()
    {
      log.confirmed.extend(ids.iter().filter_map(Value::as_str).map(str::to_string));
    } else if (kind == event_types::TASK_INPUT_ACKNOWLEDGED || kind == event_types::LISTENER_MOVED)
      && let Some(ids) = event[event_types::INPUT_IDS].as_array()
    {
      log.confirmed.extend(ids.iter().filter_map(Value::as_str).map(str::to_string));
    }
  }
  Some(log)
}

/// The ids the session's pending-inputs route lists; a gone session lists none.
fn pending_input_ids(server: &Server, id: &str) -> HashSet<String> {
  let (status, answer) =
    request(server, "GET", &format!("/api/sessions/{id}/task-inputs/pending"), None);
  if status == 404 {
    return HashSet::new();
  }
  assert_eq!(status, 200, "the pending inputs of {id}: {answer}");
  answer["items"]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(|item| item["id"].as_str().map(str::to_string))
    .collect()
}

/// A send the server accepted, with the input event it stored.
#[derive(Clone)]
struct AcceptedSend {
  session: String,
  input_event_id: String,
}

/// The sends the server accepted, shared with the load thread.
type Accepted = Mutex<Vec<AcceptedSend>>;

/// Every accepted send must still stand: in its session's chat log, and waiting for a run, held by one, confirmed
/// done, or sealed because the task closed. A permanently deleted session took its messages with it. Returns the
/// four counts for the report.
fn check_accepted_inputs(
  server: &Server,
  home: &Path,
  accepted: &Accepted,
) -> (usize, usize, usize, usize) {
  let mut by_session = BTreeMap::<String, Vec<String>>::new();
  for send in accepted.lock().expect("the accepted log").iter() {
    by_session.entry(send.session.clone()).or_default().push(send.input_event_id.clone());
  }
  let (mut waiting, mut held, mut done, mut sealed) = (0, 0, 0, 0);
  for (session, ids) in by_session {
    if !home.join("sessions").join(&session).is_dir() {
      continue;
    }
    // A message moves from pending to a run to a confirmation in the log, so reading in that order cannot miss one
    // that moves between two reads.
    let pending = pending_input_ids(server, &session);
    let claimed: HashSet<String> = all_runs(server, &session)
      .iter()
      .flat_map(|run| run["input_event_ids"].as_array().into_iter().flatten())
      .filter_map(|id| id.as_str().map(str::to_string))
      .collect();
    let log = session_log(home, &session).expect("the chat log of an accepted session");
    for id in ids {
      assert!(
        log.event_ids.contains(&id),
        "the accepted input {id} of {session} is not in its chat log"
      );
      if log.confirmed.contains(&id) {
        done += 1;
      } else if pending.contains(&id) {
        waiting += 1;
      } else if claimed.contains(&id) {
        held += 1;
      } else if log.closed || log.sealed.contains(&id) {
        sealed += 1;
      } else {
        panic!("the accepted input {id} of open session {session} waits nowhere");
      }
    }
  }
  (waiting, held, done, sealed)
}

/// The launch-failure log line must never appear: a run that should launch either launches or fails as a run.
fn assert_no_launch_failures(root: &Path) {
  let mut found = Vec::new();
  if let Ok(entries) = fs::read_dir(root) {
    for entry in entries.flatten() {
      let name = entry.file_name().to_string_lossy().into_owned();
      if !(name.starts_with("server") && name.ends_with(".log")) {
        continue;
      }
      if let Ok(text) = fs::read_to_string(entry.path()) {
        found.extend(
          text
            .lines()
            .filter(|line| line.contains("task_run_launch_failed"))
            .map(|line| format!("{name}: {line}")),
        );
      }
    }
  }
  assert!(found.is_empty(), "launch failures in the server logs:\n{}", found.join("\n"));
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
  assert_no_launch_failures(mock.root.path());
}

/// The kill test's default rounds; `CHARLIEBOT_STATE_KILL_ROUNDS` raises it to 30 or more.
const KILL_ROUNDS: usize = 6;

/// The file-size limit the full-disk check gives the server: under what the state database's write-ahead log needs
/// for the check's commits, over what every session file stays.
const DISK_LIMIT: u64 = 128 * 1024;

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
    "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {ACCESS_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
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
    "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {ACCESS_KEY}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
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

/// One step of the mixed load: create, send, rename, archive and unarchive, delete, stop a live run, or cancel, on
/// the port the current server holds. Every step tolerates the server being down. `deletes` allows the delete step:
/// while the database decides a session delete is not yet a job, so that mode deletes no session.
fn load_step(
  port: &AtomicUsize,
  pool: &Pool,
  seq: &AtomicUsize,
  accepted: &Accepted,
  stops: &AtomicUsize,
  deletes: bool,
) {
  let port = port.load(Ordering::Relaxed) as u16;
  let n = seq.fetch_add(1, Ordering::Relaxed);
  let target = |pool: &Pool| -> Option<String> {
    let pool = pool.lock().expect("the pool");
    (!pool.is_empty()).then(|| pool[n % pool.len()].clone())
  };
  match n % 7 {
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
      // Every fifth send asks for a turn that fails, so the load holds failed runs too.
      let content =
        if n % 35 == 29 { format!("load {n} state-rows-fail") } else { format!("load {n}") };
      if let Some((202, answer)) = try_port(
        port,
        "POST",
        &format!("/api/chat/{id}/message"),
        Some(&json!({"content": content, "request_id": format!("l{n}")})),
      ) && answer["status"] == "accepted"
        && let Some(input_event_id) = answer["input_event_id"].as_str()
      {
        accepted
          .lock()
          .expect("the accepted log")
          .push(AcceptedSend { session: id, input_event_id: input_event_id.to_string() });
      }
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
      if deletes {
        let id = pool.lock().expect("the pool").first().cloned();
        if let Some(id) = id {
          let deleted =
            try_port(port, "DELETE", &format!("/api/sessions/{id}/permanent"), Some(&json!({})));
          if deleted.is_some_and(|(status, _)| status < 300) {
            pool.lock().expect("the pool").retain(|kept| kept != &id);
          }
        }
      }
    }
    5 => {
      // A stop of a live run: poll briefly for a running run of a pool session, then send its cancel.
      for _ in 0..8 {
        let id = target(pool);
        let Some(id) = id else { return };
        let found =
          try_port(port, "GET", &format!("/api/sessions/{id}/runs?limit=20&order=desc"), None)
            .and_then(|(status, answer)| (status == 200).then_some(answer))
            .and_then(|answer| {
              answer["items"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|run| run["state"] == "running" && run["pid"].is_number())
                .and_then(|run| run["id"].as_str().map(str::to_string))
            });
        let Some(run_id) = found else {
          thread::sleep(Duration::from_millis(60));
          continue;
        };
        if let Some((status, _)) = try_port(
          port,
          "POST",
          &format!("/api/sessions/{id}/runs/{run_id}/cancel"),
          Some(&json!({"request_id": format!("rc{n}")})),
        ) && status < 300
        {
          stops.fetch_add(1, Ordering::Relaxed);
        }
        return;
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
/// Returns whether a live agent met the kill.
fn kill_after_run_registered(server: &mut Server, mock: &MockHome, accepted: &Accepted) -> bool {
  let id = create(server, &json!({"name": "kill run"}));
  let sent = call(
    server,
    "POST",
    &format!("/api/chat/{id}/message"),
    &json!({"content": "a made-up request", "request_id": "kill-run"}),
  );
  if let Some(input_event_id) = sent["input_event_id"].as_str() {
    accepted
      .lock()
      .expect("the accepted log")
      .push(AcceptedSend { session: id.clone(), input_event_id: input_event_id.to_string() });
  }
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
  // The record lands before the spawn; wait for the stand-in so the kill meets it live. A stand-in that
  // answers first leaves the kill after the registration all the same.
  let deadline = Instant::now() + Duration::from_secs(5);
  let mut live = false;
  while Instant::now() < deadline {
    if live_agents(mock) > 0 {
      live = true;
      break;
    }
    if let Some((200, answer)) =
      try_request(server, "GET", &format!("/api/sessions/{id}/runs"), None)
      && answer
        .as_array()
        .or_else(|| answer["runs"].as_array())
        .or_else(|| answer["items"].as_array())
        .is_some_and(|runs| !runs.is_empty() && runs.iter().all(|run| !run["ended_at"].is_null()))
    {
      break;
    }
    thread::sleep(Duration::from_millis(10));
  }
  server.sigkill();
  live
}

/// Kill the server right after a session's permanent delete returns. Returns whether a live agent met the kill.
fn kill_after_session_delete(server: &mut Server, mock: &MockHome) -> bool {
  let id = create(server, &json!({"name": "kill delete"}));
  call(server, "DELETE", &format!("/api/sessions/{id}/permanent"), &json!({}));
  let live = live_agents(mock) > 0;
  server.sigkill();
  live
}

/// Kill the server right after a send is accepted: its line and job are committed, its sync may not be. While the
/// database decides a session delete is not yet a job, so a kill right after one would bring the session back; this
/// named point stands in its place. Returns whether a live agent met the kill.
fn kill_after_accepted_send(server: &mut Server, mock: &MockHome, accepted: &Accepted) -> bool {
  let id = create(server, &json!({"name": "kill send"}));
  let sent = call(
    server,
    "POST",
    &format!("/api/chat/{id}/message"),
    &json!({"content": "a made-up request", "request_id": "kill-send"}),
  );
  if let Some(input_event_id) = sent["input_event_id"].as_str() {
    accepted
      .lock()
      .expect("the accepted log")
      .push(AcceptedSend { session: id, input_event_id: input_event_id.to_string() });
  }
  let live = live_agents(mock) > 0;
  server.sigkill();
  live
}

/// Renames session `id` in its file while no server runs, as a write whose row the kill lost. No load touches the
/// session, so only the next start's walk can bring its row up to date.
fn rename_on_disk(home: &Path, id: &str, name: &str) {
  let path = home.join("sessions").join(id).join("metadata.json");
  let text = fs::read_to_string(&path).expect("the session file");
  let mut meta: Value = serde_json::from_str(&text).expect("the session file is JSON");
  meta["name"] = json!(name);
  fs::write(&path, meta.to_string()).expect("the session file is written");
}

/// Leave a due document as it is, empty it, or give it an older text it had; `docs` remembers the texts it had.
fn cut_doc(path: &Path, rng: &mut Rng, docs: &mut HashMap<PathBuf, Vec<Vec<u8>>>) {
  let Ok(bytes) = fs::read(path) else { return };
  let history = docs.entry(path.to_path_buf()).or_default();
  if history.last() != Some(&bytes) {
    history.push(bytes.clone());
  }
  match rng.below(3) {
    0 => {}
    1 => fs::write(path, b"").expect("the document is emptied"),
    _ => {
      let older: Vec<&Vec<u8>> = history.iter().filter(|text| **text != bytes).collect();
      if !older.is_empty()
        && let Some(text) = older.get(rng.below(older.len() as u64) as usize)
      {
        fs::write(path, text).expect("the document gets an older text");
      }
    }
  }
}

/// What a power loss can leave of the home's files, read from the killed server's last commit: a session log cut at
/// a random byte at or after the offset of its first owed entry — never before what a commit agreed on, and now and
/// then ending in a run of zero bytes — and a document whose copy is due left, emptied, or given an older text.
/// Answers whether a cut removed at least one owed line. `docs` remembers the texts the due documents had.
fn power_cut(home: &Path, rng: &mut Rng, docs: &mut HashMap<PathBuf, Vec<Vec<u8>>>) -> bool {
  let database = home.join("state.sqlite3");
  // The owed entries of each session, as the byte spans of the log lines they hold.
  let mut owed: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
  for (session, row) in
    charliebot_state_db::owed_lines(&database).expect("the killed database's owed rows read")
  {
    for entry in row.text.split('\n') {
      let Some((offset, line)) = entry.split_once(' ') else { continue };
      let Ok(offset) = offset.parse::<u64>() else { continue };
      owed.entry(session.clone()).or_default().push((offset, offset + line.len() as u64 + 1));
    }
  }
  let marks = charliebot_state_db::file_marks(&database).expect("the killed database's marks read");
  let mut removed = false;
  for (id, _, log_sig) in &marks.sessions {
    let Some(entries) = owed.get(id) else { continue };
    let agreed = log_sig.map_or(0, |mark| mark.size);
    let low = entries.iter().map(|(offset, _)| *offset).min().unwrap_or(0).max(agreed);
    let path = home.join("sessions").join(id).join("data/chat_events.jsonl");
    let Ok(meta) = fs::metadata(&path) else { continue };
    let len = meta.len();
    if low >= len {
      continue;
    }
    let cut = low + rng.below(len - low + 1);
    let mut file = fs::OpenOptions::new().write(true).open(&path).expect("the log opens");
    file.set_len(cut).expect("the log is cut");
    if rng.below(4) == 0 {
      file.seek(SeekFrom::End(0)).expect("the cut end seeks");
      let zeros = vec![0u8; 1 + rng.below(64) as usize];
      file.write_all(&zeros).expect("the zero run is written");
    }
    drop(file);
    removed |= entries.iter().any(|(_, end)| *end > cut);
  }
  for (id, meta_sig, _) in &marks.sessions {
    if meta_sig.is_some_and(|mark| mark.copy_due) {
      cut_doc(&home.join("sessions").join(id).join("metadata.json"), rng, docs);
    }
  }
  for (session, run, file_sig) in &marks.runs {
    if file_sig.is_some_and(|mark| mark.copy_due) {
      cut_doc(
        &home.join("sessions").join(session).join("data/runs").join(run).join("metadata.json"),
        rng,
        docs,
      );
    }
  }
  removed
}

/// Every send the server answered with a success stands exactly once in its session's chat log.
fn assert_accepted_inputs_once(home: &Path, accepted: &Accepted) {
  let mut by_session = BTreeMap::<String, HashSet<String>>::new();
  for send in accepted.lock().expect("the accepted log").iter() {
    by_session.entry(send.session.clone()).or_default().insert(send.input_event_id.clone());
  }
  for (session, ids) in by_session {
    let path = home.join("sessions").join(&session).join("data/chat_events.jsonl");
    let text = fs::read_to_string(&path).expect("the chat log of an accepted session");
    let mut seen: HashMap<String, usize> = HashMap::new();
    for line in text.lines() {
      let Ok(event) = serde_json::from_str::<Value>(line) else { continue };
      if let Some(id) = event["id"].as_str() {
        *seen.entry(id.to_string()).or_default() += 1;
      }
    }
    for id in ids {
      let count = seen.get(&id).copied().unwrap_or(0);
      assert_eq!(count, 1, "the accepted input {id} of {session} stands {count} times");
    }
  }
}

/// The checks after each start while the database decides: the repair ran with no failed session and no damage
/// report, every accepted send stands exactly once, the outside rename was undone because the row wins, and
/// `state check` exits 0 — the same bar [`after_start`] holds for the files.
fn after_start_deciding(home: &Path, seed: u64, log: &Path, accepted: &Accepted, idle: &str) {
  await_state_sync(log);
  let text = fs::read_to_string(log).expect("the server log reads");
  let repair = text
    .lines()
    .find(|line| line.contains("state_repair_complete"))
    .unwrap_or_else(|| panic!("seed {seed}: no state_repair_complete in {}", log.display()));
  let failed = repair
    .split_whitespace()
    .find_map(|word| word.strip_prefix("failed="))
    .and_then(|count| count.parse::<usize>().ok())
    .unwrap_or_else(|| panic!("seed {seed}: no failed count in {repair}"));
  assert_eq!(failed, 0, "seed {seed}: {repair}");
  assert!(
    !text.contains("state_repair_damaged_log") && !text.contains("state_db_rebuild"),
    "seed {seed}: a damage report in {}",
    log.display()
  );
  assert_accepted_inputs_once(home, accepted);
  let meta: Value = serde_json::from_str(
    &fs::read_to_string(home.join("sessions").join(idle).join("metadata.json"))
      .expect("the idle session's metadata reads"),
  )
  .expect("the idle metadata is JSON");
  assert_eq!(meta["name"].as_str(), Some("idle"), "seed {seed}: the row did not win the rename");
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

/// The env that turns the database's authority on for a test server (`user_version` 2 decides).
const DB_DECIDES: &[(&str, &str)] = &[("CHARLIEBOT_TEST_DATABASE_DECIDES", "1")];

/// A server under a mixed load is SIGKILLed at seeded-random moments and started again; `state check` exits 0 after
/// every start. `CHARLIEBOT_STATE_KILL_ROUNDS` raises the rounds (30 or more for the long measurement) and
/// `CHARLIEBOT_STATE_KILL_SEED` fixes the seed; a failure prints the seed and the check's differences.
#[test]
#[ignore = "integration"]
fn a_killed_server_leaves_rows_that_check_clean() {
  kill_test(false)
}

/// The same kill test with the database deciding (`user_version` 2): before about half the restarts the home gets
/// what a power loss can leave — a log cut inside its owed span, a due document left, emptied or given an older
/// text — and the start's repair brings the files back to the committed rows. Two differences from the files'
/// mode: an outside file edit is undone by the next start because the row wins, and no session is deleted — a
/// session delete is not yet a job, so a kill right after one would bring it back; the second named kill point is
/// right after an accepted send instead.
#[test]
#[ignore = "integration"]
fn a_killed_server_leaves_rows_that_check_clean_with_the_database_deciding() {
  kill_test(true)
}

/// The kill test's body, shared by its two modes: `deciding` runs every server with the database's authority on at
/// `user_version` 2, cuts the home like a power loss before about half the restarts, and holds the stronger checks.
fn kill_test(deciding: bool) {
  let seed = kill_seed();
  let rounds = std::env::var("CHARLIEBOT_STATE_KILL_ROUNDS")
    .ok()
    .and_then(|value| value.parse().ok())
    .unwrap_or(KILL_ROUNDS);
  eprintln!(
    "state kill test{}: {rounds} rounds, seed {seed}",
    if deciding { " (database deciding)" } else { "" }
  );
  let mut rng = Rng(seed | 1);
  let mock = mock_home();
  // While the database decides, server-0 only warms the database at `user_version` 1 — its one change is `idle` —
  // then the version rises to 2 and every later server runs with the switch on. The files' mode keeps server-0 as
  // round 0's server.
  let mut server = start_code_server(&mock, "server-0.log", &[]);
  let idle = create(&server, &json!({"name": "idle"}));
  let mut next_log = 1;
  if deciding {
    await_state_sync(&mock.root.path().join("server-0.log"));
    server.sigkill();
    drop(server);
    Connection::open(mock.home.join("state.sqlite3"))
      .expect("the state database opens")
      .pragma_update(None, "user_version", 2)
      .expect("the version is set");
    server = start_code_server(&mock, "server-1.log", DB_DECIDES);
    next_log = 2;
  }
  let port = Arc::new(AtomicUsize::new(usize::from(server.port())));
  let stop = Arc::new(AtomicBool::new(false));
  let pool = Arc::new(Pool::new(Vec::new()));
  let seq = Arc::new(AtomicUsize::new(0));
  let accepted = Arc::new(Accepted::default());
  let stops = Arc::new(AtomicUsize::new(0));
  // The same load in both modes; the deciding mode deletes no session.
  let deletes = !deciding;
  let load = {
    let (port, stop, pool, seq, accepted, stops) = (
      Arc::clone(&port),
      Arc::clone(&stop),
      Arc::clone(&pool),
      Arc::clone(&seq),
      Arc::clone(&accepted),
      Arc::clone(&stops),
    );
    thread::spawn(move || {
      let mut failures = 0u32;
      while !stop.load(Ordering::Relaxed) {
        load_step(&port, &pool, &seq, &accepted, &stops, deletes);
        // A killed server answers nothing until the next start; wait out the gap instead of spinning.
        failures = if port.load(Ordering::Relaxed) == 0 { failures + 1 } else { 0 };
        thread::sleep(Duration::from_millis(if failures > 0 { 200 } else { 20 }));
      }
    })
  };
  // The texts the due documents had, for the power cut's older-text choice.
  let mut doc_texts: HashMap<PathBuf, Vec<Vec<u8>>> = HashMap::new();
  let (mut power_cuts, mut owed_cuts) = (0usize, 0usize);
  let mut live_kills = 0usize;
  for round in 0..rounds {
    // The first two kills land on the two named points; the rest pick a random moment in the load.
    let met_live = match round {
      0 => kill_after_run_registered(&mut server, &mock, &accepted),
      1 if deciding => kill_after_accepted_send(&mut server, &mock, &accepted),
      1 => kill_after_session_delete(&mut server, &mock),
      _ => {
        thread::sleep(Duration::from_millis(rng.below(900)));
        let met = live_agents(&mock) > 0;
        server.sigkill();
        met
      }
    };
    live_kills += usize::from(met_live);
    drop(server);
    port.store(0, Ordering::Relaxed);
    rename_on_disk(&mock.home, &idle, &format!("idle {round}"));
    // About half the restarts find the home as a power loss left it.
    if deciding && rng.below(2) == 0 {
      power_cuts += 1;
      owed_cuts += usize::from(power_cut(&mock.home, &mut rng, &mut doc_texts));
    }
    let log = format!("server-{next_log}.log");
    next_log += 1;
    server = start_code_server(&mock, &log, if deciding { DB_DECIDES } else { &[] });
    port.store(usize::from(server.port()), Ordering::Relaxed);
    let log_path = mock.root.path().join(&log);
    if deciding {
      after_start_deciding(&mock.home, seed, &log_path, &accepted, &idle);
    } else {
      after_start(&mock.home, seed, &log_path);
    }
  }
  stop.store(true, Ordering::Relaxed);
  load.join().expect("the load thread ends");
  assert_rows_follow(&mock.home);
  // The last start's recovery and dispatch settle every run and input: each run reaches one final state, and each
  // accepted message waits, is held by a run, is done, or stands sealed in a task that closed.
  let settled = settled_runs(&server, &mock.home);
  let (waiting, held, done, sealed) = check_accepted_inputs(&server, &mock.home, &accepted);
  assert_no_launch_failures(mock.root.path());
  // A run's final state lands before its process is reaped, and a successor can launch in the gap, so the
  // stand-in's last second can outlive the records. A gate a killed server left stopped stays stopped until a
  // later start resumes it; the last start had its chance, so the check resumes it and lets it answer. A
  // leaked running agent never ends.
  let deadline = Instant::now() + Duration::from_secs(30);
  loop {
    let agents = agent_procs(&mock);
    if agents.is_empty() {
      break;
    }
    for agent in &agents {
      if agent.stopped {
        let _ = signal::kill(Pid::from_raw(i32::try_from(agent.pid).unwrap_or(0)), Signal::SIGCONT);
      }
    }
    assert!(
      Instant::now() < deadline,
      "an agent process outlived the test:\n{}",
      agents.iter().map(|agent| agent.line.as_str()).collect::<Vec<_>>().join("\n")
    );
    thread::sleep(Duration::from_millis(100));
  }
  // Quiesced: the load is stopped and every run and agent ended. The live writer has the last changes
  // within moments, so no session is owed and the waiting rows are the pending read's answer.
  assert_rows_follow(&mock.home);
  assert_check_clean(&mock.home);
  assert_waiting_rows_match_pending(&server, &mock.home);
  let total = settled.iter().map(|(_, runs)| runs.len()).sum::<usize>();
  let count = |state: &str| {
    settled.iter().flat_map(|(_, runs)| runs.iter()).filter(|run| run["state"] == state).count()
  };
  // The run records and the processes prove the agents launched; a clean log alone would not.
  assert!(count("success") > 0, "seed {seed}: no run succeeded");
  assert!(live_kills > 0, "seed {seed}: no kill met a live agent");
  let stops_sent = stops.load(Ordering::Relaxed);
  eprintln!(
    "state kill test{}: {rounds} rounds, seed {seed}: {live_kills} kills met a live agent; \
     {total} runs: {} succeeded, {} failed, {} interrupted, {} stopped; \
     {stops_sent} live-run stops sent; \
     {waiting} inputs waiting, {held} held, {done} done, {sealed} sealed{}",
    if deciding { " (database deciding)" } else { "" },
    count("success"),
    count("failed"),
    count("interrupted"),
    count("stopped"),
    if deciding {
      format!("; {power_cuts} power cuts, {owed_cuts} removed at least one owed line")
    } else {
      String::new()
    },
  );
}

/// A test server started with the database deciding repairs its session files before it serves: a fact line that no
/// commit holds is gone.
#[test]
#[ignore = "integration"]
fn a_start_with_the_database_deciding_removes_an_uncommitted_line() {
  let mock = mock_home();
  let mut server = start_code_server(&mock, "server-0.log", &[]);
  await_state_sync(&mock.root.path().join("server-0.log"));
  let id = create(&server, &json!({"name": "repaired"}));
  assert_rows_follow(&mock.home);
  server.sigkill();
  drop(server);
  Connection::open(mock.home.join("state.sqlite3"))
    .expect("the state database opens")
    .pragma_update(None, "user_version", 2)
    .expect("the version is set");
  let log = mock.home.join("sessions").join(&id).join("data/chat_events.jsonl");
  let committed = fs::read_to_string(&log).expect("the log reads");
  let uncommitted = r#"{"id":"never","type":"user","actor":"user","content":"made up"}"#;
  fs::write(&log, format!("{committed}{uncommitted}\n")).expect("the log is written");

  let server =
    start_code_server(&mock, "server-1.log", &[("CHARLIEBOT_TEST_DATABASE_DECIDES", "1")]);
  let lines = fs::read_to_string(mock.root.path().join("server-1.log")).expect("the server log");
  assert!(lines.contains("state_repair_complete"), "{lines}");
  // The server may have appended its own lines since.
  let now = fs::read_to_string(&log).expect("the log reads");
  assert!(now.starts_with(&committed) && !now.contains(uncommitted), "{now}");
  drop(server);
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
  let warm_runs = runs_when(&server, &warm, ended);
  assert_succeeded(&warm_runs);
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
  let sent_runs = runs_when(&server, &sent, ended);
  timed("send and run", start);
  assert_succeeded(&sent_runs);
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

  // Past the busy wait the server's writes fail and the fault reaches the log; the notes wait for the lock's
  // release. The logged fault is the durable sign the writes are failing, so the lock goes only after it.
  let log = mock.root.path().join("server.log");
  let deadline = Instant::now() + Duration::from_secs(50);
  loop {
    let text = fs::read_to_string(&log).unwrap_or_default();
    if text.lines().any(|line| line.contains("state_db_fault")) {
      break;
    }
    assert!(Instant::now() < deadline, "the locked database never faulted:\n{text}");
    thread::sleep(Duration::from_millis(100));
  }
  holder.execute_batch("ROLLBACK").expect("the lock is released");
  drop(holder);
  assert_rows_follow_within(&mock.home, Duration::from_secs(30));
  assert_no_launch_failures(mock.root.path());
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
  let warm_runs = runs_when(&warm, &id, ended);
  assert_succeeded(&warm_runs);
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
    let runs = runs_when(&server, &id, ended);
    assert_succeeded(&runs);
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
  assert_no_launch_failures(mock.root.path());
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
  let mock = mock_home();
  // The bound session the recycle task wakes, and the task itself.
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
  assert_no_launch_failures(mock.root.path());
}

/// A live change reaches its message rows with no restart: `state check` passes with none owed, and the
/// waiting rows are the pending read's answer.
#[test]
#[ignore = "integration"]
fn live_changes_reach_their_message_rows() {
  let mock = mock_home();
  let server = start_code_server(&mock, "server.log", &[]);
  await_state_sync(&mock.root.path().join("server.log"));
  let id = create(&server, &json!({"name": "live"}));
  call(
    &server,
    "POST",
    &format!("/api/chat/{id}/message"),
    &json!({"content": "a made-up request", "request_id": "live-1"}),
  );
  assert_succeeded(&runs_when(&server, &id, ended));
  assert_rows_follow_within(&mock.home, Duration::from_secs(20));
  assert_check_clean(&mock.home);
  assert_waiting_rows_match_pending(&server, &mock.home);
}
