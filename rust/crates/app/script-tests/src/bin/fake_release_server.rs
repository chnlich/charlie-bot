//! The stand-in for a release's `charliebot-server` in the switch tests. It serves the routes and log lines that the
//! switch reads, with its behavior from `behavior.json` beside it and its home from CHARLIEBOT_HOME.
//!
//! Each request past the version probe is appended to `calls.log` beside the program, as "METHOD PATH". At startup it
//! logs a recovery line for each live run record when it adopts runs, and a line for each live run that names the
//! run. Then it logs `server_ready`. Every log line comes from `logline::render`, as the server writes its lines.

use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_agents::call_resolve::RESOLVE_PATH;
use charliebot_cli_common::route;
use charliebot_cli_common::skew;
use charliebot_core::config::{CONFIG_FILENAME, CREDENTIALS_FILENAME, sessions_dir_in};
use charliebot_core::event_types::{self, SHELL_TOOL};
use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::headers::{AUTHORIZATION, bearer_value};
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV;
use charliebot_core::logging;
use charliebot_core::logline;
use charliebot_core::paging;
use charliebot_core::repo_root::REPO_ROOT_ENV;
use charliebot_core::run_token::RUN_IDENTITY_UNKNOWN_DETAIL;
use charliebot_core::server_flags::CHECK_CONFIG_FLAG;
use charliebot_core::timefmt;
use charliebot_session_api::api as session_routes;
use charliebot_store::layout;
use charliebot_store::metadata::{MetadataReadError, PARENT_SESSION_ID, REPO_PATH_FIELD};
use charliebot_store::projection::{EVENT_COUNT_FIELD, PENDING_DRAFT_FIELD};
use charliebot_store::run_records::{
  ENDED_AT_FIELD, OBSERVATION_BRANCH_NAME, OBSERVATION_REPO_PATH, OBSERVATION_WORKTREE_PATH,
  RUN_EVENTS_NAME, event_line, read_run_metadata,
};
use charliebot_tasks::master_run::MASTER_CC_RESUMING_EVENT;
use charliebot_tasks::routes as task_routes;
use http::StatusCode;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

// The launcher fixture uses the send half; this process uses only the receive half.
#[allow(dead_code)]
#[path = "../fd_handoff.rs"]
mod fd_handoff;
// This process binds the switch's port only; the test side reserves it.
#[allow(dead_code)]
#[path = "../port_reservation.rs"]
mod port_reservation;

const PROBE_SESSION: &str = "probe-session";
const LISTENER_HANDOFF_SOCKET_ENV: &str = "CHARLIEBOT_TEST_LISTENER_HANDOFF_SOCKET";
/// The delegation check's parent session, the child session its task runs in, and the task's run.
const PARENT_SESSION: &str = "delegation-session";
const CHILD_SESSION: &str = "delegation-child";
const TASK_RUN: &str = "task-run";
const FAILOVER_RUN: &str = "failover-run";
const TERMINAL: [&str; 4] = ["success", "failed", "interrupted", "stopped"];
const ACCEPTED: u16 = 202;

/// The runs listing of the caller session answers the run that a run token names, of the kind `caller_run_kind` gives.
const CALLER_RUNS_PREFIX: &str = "/api/sessions/caller-session/runs?";
const CALLER_RUN_ID: &str = "caller-run";
static MESSAGE_PATH: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"^/api/chat/[^/]+/message$").expect("regex"));
static RUNS_LISTING: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"^/api/sessions/[^/]+/runs\?.*$").expect("regex"));
static PROBE_CANCEL: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^/api/sessions/probe-session/runs/([^/]+)/cancel$").expect("regex")
});

/// What one test sets for this server. Every field is required: the test writes the full set.
#[derive(Deserialize)]
struct Behavior {
  check_config: String,
  /// A file under CHARLIEBOT_REPO_ROOT that `--check-config` requires, as the agent gh wrapper is. Empty requires none.
  check_config_requires: String,
  adopt: bool,
  run_state: String,
  output: String,
  output_after_polls: u64,
  cancel: String,
  followup: String,
  message_status: u16,
  archive_runs_delay: f64,
  archive_runs_delay_after: u64,
  /// Seconds the probe session's archive waits before it answers, as an archive does on a loaded server. Zero answers at
  /// once.
  archive_delay: f64,
  ignore_sigterm: bool,
  delegate: String,
  task_state: String,
  worktree: String,
  task_error: String,
  /// The first tool result written to the delegated run's event log.
  /// Its value is `none`, `ok` (a shell command that did not error and printed output), `ok-no-output` (a shell
  /// command that did not error and printed nothing), `failed` (a shell command that errored) or `not-command`
  /// (another tool).
  first_command: String,
  /// The event-log dialect the delegated run's rows are written in: `claude` (Claude Code's init event and
  /// assistant/user blocks), `devin-export` (Devin's print/export flat rows, whose exec input names `workdir`) or
  /// `devin-acp` (the ACP flat rows, whose input names no workdir).
  first_command_shape: String,
  /// A top-level key appended to config.yaml when the server starts, as an edit another session makes during a switch.
  /// Empty appends nothing.
  adds_config_key: String,
  /// Whether the server gets to `server_ready`. `false` exits before it listens.
  reaches_ready: bool,
  /// A top-level key that `--check-config` refuses when config.yaml names it. Empty refuses nothing.
  refuses_config_key: String,
  /// A top-level key required when the server starts. Empty requires none.
  start_requires_config_key: String,
  /// The probe run's error event, written to its event log as the server writes a launch failure. Empty writes none.
  probe_error: String,
  /// The probe session's assistant_error chat event, written to the session's chat events as the dispatch layer
  /// writes a turn-level failure the run never launched for. Empty writes none.
  probe_chat_error: String,
  /// What the delegated session does after the check's clear pass, its first listing of the session's runs that is
  /// not newest first. `none` changes nothing. `running` starts a failover run of the task in the task's worktree, as
  /// the server does when a quota failure moves a run to another backend. `unreadable` answers every later listing
  /// of the session with a server error, and `garbled` with a 200 body that is not a runs page.
  failover_after_clear: String,
  /// Whether the probe run ends success once its answer is out, as a chat turn ends after its reply. `false` leaves
  /// the run open until the probe's wait or a stop ends it.
  probe_run_settles: bool,
  /// Seconds from the probe's message until the probe run ends success, as a turn ends once its reply and its follow-up
  /// work are done. Zero ends the run as `probe_run_settles` says.
  probe_run_ends_after_s: f64,
  /// Whether the delegated task ends success once its first command passed, as a script-run ends after its answer.
  /// `false` leaves the task open until a stop ends it.
  task_settles: bool,
  /// How many newest-first listings of the delegated session answer the task still running before it settles. The
  /// listing after that one answers success.
  task_settles_after_reads: u64,
  /// How many assistant messages the delegated session's bootstrap holds, as the task's run leaves them in the
  /// session's transcript. A healthy run leaves one.
  task_assistant_messages: u64,
  /// The route whose requests this server leaves unanswered: `none`, or one of `create`, `message`, `runs`,
  /// `delegated_runs`, `bootstrap`, `delegate` and `archive`. `delegated_runs` is the runs listing of the delegated
  /// session alone. The server reads each such request and drops the connection with no response, which curl reports
  /// as HTTP 000, as a server busy after boot does.
  unanswered_route: String,
  /// How many requests to `unanswered_route` go unanswered. Requests after that count are answered as the behavior says.
  unanswered_count: u64,
  /// The kind of the run that the caller session's runs listing answers, which a run token names. The switch's caller
  /// check reads it. Empty leaves the caller session unknown, so the listing answers no run.
  caller_run_kind: String,
  /// What the server does with the version route. `answers` answers it. `silent` reads the request and holds its
  /// connection with no answer. `stops` stops this process (SIGSTOP) after `server_ready`, before it accepts any
  /// connection, so a request waits unread in the kernel.
  version_route: String,
}

/// One run of the probe session, in the order the server created it.
struct RunRecord {
  id: String,
  state: String,
}

/// What the server has done so far: the probe session's runs, the read counts, and the delegated task with its
/// failover run, and the answer that every later listing of the delegated session gets once the behavior breaks it.
#[derive(Default)]
struct State {
  runs: Vec<RunRecord>,
  bootstrap_reads: u64,
  run_listings: u64,
  /// The newest-first listings of the delegated session, which the task's settle counts.
  task_reads: u64,
  /// Whether the probe's bootstrap has shown its answer. The probe run settles on the first listing after this.
  probe_answered: bool,
  /// When the probe's message was accepted, which a timed probe run ends from.
  probe_sent_at: Option<Instant>,
  task: Option<Value>,
  failover: Option<Value>,
  child_broken_answer: Option<(u16, Value)>,
  /// The requests to the unanswered route that this server has left unanswered so far.
  unanswered: u64,
}

struct Server {
  dir: PathBuf,
  home: PathBuf,
  key: String,
  behavior: Behavior,
  state: Mutex<State>,
}

fn main() {
  if let Err(error) = serve() {
    eprintln!("fake server: {error}");
    process::exit(1);
  }
}

fn serve() -> io::Result<()> {
  let program = env::current_exe()?;
  let dir =
    program.parent().ok_or_else(|| io::Error::other("the program has no directory"))?.to_path_buf();
  let behavior: Behavior = serde_json::from_str(&fs::read_to_string(dir.join("behavior.json"))?)
    .map_err(io::Error::other)?;
  if env::args().any(|arg| arg == CHECK_CONFIG_FLAG) {
    if behavior.check_config == "fail" {
      eprintln!("config error: unknown key server.bogus");
      process::exit(1);
    }
    if !behavior.refuses_config_key.is_empty() {
      let home = PathBuf::from(
        env::var_os(CHARLIEBOT_HOME_ENV)
          .ok_or_else(|| io::Error::other(format!("{CHARLIEBOT_HOME_ENV} is not set")))?,
      );
      if config_names_key(&home, &behavior.refuses_config_key)? {
        eprintln!("charliebot-server: unknown config key(s) '{}'", behavior.refuses_config_key);
        process::exit(1);
      }
    }
    if !behavior.check_config_requires.is_empty() {
      let root = env::var_os(REPO_ROOT_ENV)
        .ok_or_else(|| io::Error::other(format!("{REPO_ROOT_ENV} is not set")))?;
      let required = PathBuf::from(root).join(&behavior.check_config_requires);
      if !required.exists() {
        eprintln!("config error: {} is missing", required.display());
        process::exit(1);
      }
    }
    process::exit(0);
  }
  if behavior.ignore_sigterm {
    // SAFETY: SIG_IGN installs no handler, so no code runs in the signal path.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
  }
  let home = PathBuf::from(
    env::var_os(CHARLIEBOT_HOME_ENV)
      .ok_or_else(|| io::Error::other(format!("{CHARLIEBOT_HOME_ENV} is not set")))?,
  );
  if !behavior.start_requires_config_key.is_empty()
    && !config_names_key(&home, &behavior.start_requires_config_key)?
  {
    return Err(io::Error::other("required start config key is missing"));
  }
  let config = fs::read_to_string(home.join(CONFIG_FILENAME))?;
  let port: u16 = capture(r"(?m)^\s*port:\s*(\d+)", &config)?.parse().map_err(io::Error::other)?;
  let key = capture(r"access_key:\s*(\S+)", &fs::read_to_string(home.join(CREDENTIALS_FILENAME))?)?;
  if !behavior.adds_config_key.is_empty() {
    append_config_key(&home, &behavior.adds_config_key)?;
  }
  if !behavior.reaches_ready {
    return Err(io::Error::other("the stand-in exits before server_ready"));
  }
  recovery_logs(&home, behavior.adopt)?;
  let listener = if env::var(USE_INHERITED_LISTENER_ENV).as_deref() == Ok("1") {
    let stdin = io::stdin();
    let owned = stdin.as_fd().try_clone_to_owned()?;
    // SAFETY: F_SETFD reads no pointer and stdin is a descriptor owned by this process.
    if unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
      return Err(io::Error::last_os_error());
    }
    TcpListener::from(owned)
  } else if let Some(name) = env::var_os(LISTENER_HANDOFF_SOCKET_ENV) {
    let stream = connect_handoff(&name)?;
    TcpListener::from(fd_handoff::receive(&stream)?)
  } else {
    port_reservation::listen_on(port)?
  };
  let address = listener.local_addr()?;
  if address.ip().to_string() != "127.0.0.1" || address.port() != port {
    return Err(io::Error::other(format!(
      "the handed listener serves {address}, not 127.0.0.1:{port}"
    )));
  }
  log(event_types::SERVER_READY_EVENT, json!({"ready_in_ms": 1}));
  if behavior.version_route == "stops" {
    // SAFETY: raise takes no pointer, and it signals this process alone.
    unsafe { libc::raise(libc::SIGSTOP) };
  }
  let server = Arc::new(Server { dir, home, key, behavior, state: Mutex::new(State::default()) });
  for stream in listener.incoming() {
    let stream = stream?;
    let server = Arc::clone(&server);
    thread::spawn(move || {
      if let Err(error) = server.handle(stream) {
        eprintln!("fake server: request failed: {error}");
      }
    });
  }
  Ok(())
}

/// The first capture group of `pattern` in `text`.
/// Connects to the handoff socket that the fixture named: `@name` is an abstract-namespace socket, any other value a path.
fn connect_handoff(name: &OsStr) -> io::Result<UnixStream> {
  match name.to_str().and_then(|text| text.strip_prefix('@')) {
    Some(abstract_name) => {
      UnixStream::connect_addr(&SocketAddr::from_abstract_name(abstract_name)?)
    }
    None => UnixStream::connect(name),
  }
}

fn capture(pattern: &str, text: &str) -> io::Result<String> {
  let regex = Regex::new(pattern).map_err(io::Error::other)?;
  let found =
    regex.captures(text).ok_or_else(|| io::Error::other(format!("no match for {pattern}")))?;
  Ok(found[1].to_string())
}

/// The startup recovery lines. A run whose record has no end gets a resume line when this server adopts runs. Every
/// such run also gets a master line, which the switch must not count as adoption.
fn recovery_logs(home: &Path, adopt: bool) -> io::Result<()> {
  let mut metas = Vec::new();
  for session in sorted_entries(&sessions_dir_in(home))? {
    for run in sorted_entries(&layout::runs_dir(&session))? {
      let meta = layout::metadata_path(&run);
      if meta.is_file() {
        metas.push(meta);
      }
    }
  }
  for path in metas {
    let meta: Value = read_run_metadata(&path).map_err(|error| match error {
      MetadataReadError::Io(error) => error,
      error @ MetadataReadError::Json(_) => io::Error::other(error.to_string()),
    })?;
    let ended_at = meta
      .get(ENDED_AT_FIELD)
      .ok_or_else(|| io::Error::other(format!("{} has no {ENDED_AT_FIELD}", path.display())))?;
    if ended_at.is_null() {
      if adopt {
        log(
          event_types::TASK_RECOVERY_RESUME_EVENT,
          json!({"session_id": meta["session_id"], (event_types::RUN_ID): meta["id"]}),
        );
      }
      log(
        MASTER_CC_RESUMING_EVENT,
        json!({"session_id": meta["session_id"], (event_types::RUN_ID): meta["id"]}),
      );
    }
  }
  Ok(())
}

fn sorted_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
  if !dir.is_dir() {
    return Ok(Vec::new());
  }
  let mut paths = fs::read_dir(dir)?
    .map(|entry| entry.map(|entry| entry.path()))
    .collect::<io::Result<Vec<_>>>()?;
  paths.sort();
  Ok(paths)
}

/// One log line on stdout, in the server's text form: the time, the level, the location, the event and its fields.
fn log(event: &str, fields: Value) {
  let Value::Object(fields) = fields else { panic!("a log line's fields are a JSON object") };
  let fields: Vec<(String, Value)> = fields.into_iter().collect();
  let location = logging::location_text(file!(), line!());
  println!("{}", logline::render(&timefmt::log_timestamp(), "info", &location, event, &fields));
}

impl Server {
  fn lock(&self) -> MutexGuard<'_, State> {
    self.state.lock().expect("the server state lock")
  }

  fn handle(&self, mut stream: TcpStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
      return Ok(());
    }
    let mut words = request_line.split_whitespace();
    let method = words.next().ok_or_else(|| io::Error::other("no request method"))?.to_string();
    let path = words.next().ok_or_else(|| io::Error::other("no request path"))?.to_string();
    let mut headers = HashMap::new();
    loop {
      let mut line = String::new();
      reader.read_line(&mut line)?;
      let line = line.trim_end();
      if line.is_empty() {
        break;
      }
      if let Some((name, value)) = line.split_once(':') {
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
      }
    }
    let length: usize = match headers.get("content-length") {
      Some(value) => value.parse().map_err(io::Error::other)?,
      None => 0,
    };
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let request: Value = if body.is_empty() {
      json!({})
    } else {
      serde_json::from_slice(&body).map_err(io::Error::other)?
    };
    if self.leaves_unanswered(&method, &path) {
      self.log_call(&method, &path)?;
      return Ok(());
    }
    // The access key opens the routes. Any other bearer is a run token, which this stand-in refuses with the detail the
    // server gives a token whose run is not active: the tests send a token of a finished run.
    let (status, reply) = match headers.get(&AUTHORIZATION.to_ascii_lowercase()) {
      Some(value) if *value == bearer_value(&self.key) => self.route(&method, &path, &request)?,
      Some(_) if self.answers_caller_runs(&path) => self.run_listing(&path),
      Some(_) => (401, json!({"detail": RUN_IDENTITY_UNKNOWN_DETAIL})),
      None => (401, json!({"detail": "unauthorized"})),
    };
    write_response(&mut stream, status, &reply)
  }

  fn route(&self, method: &str, path: &str, request: &Value) -> io::Result<(u16, Value)> {
    if method == "GET" && path == skew::VERSION_PATH {
      if self.behavior.version_route == "silent" {
        loop {
          thread::park();
        }
      }
      return Ok((200, json!({"ok": true})));
    }
    self.log_call(method, path)?;
    if method == "POST" && path == RESOLVE_PATH {
      return Ok((200, json!({"option": {"id": "synthetic-option"}})));
    }
    let delegation_prefixes = [
      task_routes::DELEGATE_PATH.to_string(),
      route::fill(session_routes::SESSION_PATH, &[PARENT_SESSION]),
      route::fill(session_routes::SESSION_PATH, &[CHILD_SESSION]),
    ];
    if delegation_prefixes.iter().any(|prefix| path.starts_with(prefix.as_str())) {
      return self.delegation(method, path, request);
    }
    if method == "POST" && path == session_routes::SESSIONS_PATH {
      let session =
        if request["name"] == "switch delegation" { PARENT_SESSION } else { PROBE_SESSION };
      self.log_body_field("create", request)?;
      return Ok((200, json!({"id": session})));
    }
    if method == "POST" && MESSAGE_PATH.is_match(path) {
      if request_id_missing(request) {
        return Ok((422, json!({"detail": "request_id is required"})));
      }
      self.log_request_id(request)?;
      if self.behavior.message_status != ACCEPTED {
        return Ok((self.behavior.message_status, json!({"detail": "message refused"})));
      }
      {
        let mut state = self.lock();
        state
          .runs
          .push(RunRecord { id: "probe-run".to_string(), state: self.behavior.run_state.clone() });
        state.probe_sent_at = Some(Instant::now());
      }
      self.write_probe_error()?;
      self.write_probe_chat_error()?;
      return Ok((ACCEPTED, json!({(event_types::INPUT_EVENT_ID): "probe-input"})));
    }
    if method == "GET" && RUNS_LISTING.is_match(path) {
      return Ok(self.run_listing(path));
    }
    if method == "GET"
      && path == route::fill(session_routes::SESSION_BOOTSTRAP_PATH, &[PROBE_SESSION])
    {
      return Ok((200, self.bootstrap()));
    }
    if method == "POST"
      && let Some(found) = PROBE_CANCEL.captures(path)
    {
      return Ok(self.cancel_probe_run(&found[1]));
    }
    if method == "POST" && path == route::fill(task_routes::SESSION_ARCHIVE_PATH, &[PROBE_SESSION])
    {
      return Ok(self.archive_probe_session(request));
    }
    Ok((404, json!({"detail": "not found"})))
  }

  /// The probe run's error event, when the behavior names one: the run's log is where the server writes a failure.
  fn write_probe_error(&self) -> io::Result<()> {
    if self.behavior.probe_error.is_empty() {
      return Ok(());
    }
    let run_dir =
      layout::runs_dir(&sessions_dir_in(&self.home).join(PROBE_SESSION)).join("probe-run");
    fs::create_dir_all(&run_dir)?;
    fs::write(
      run_dir.join(RUN_EVENTS_NAME),
      event_line(&json!({"type": "error", "message": self.behavior.probe_error})),
    )
  }

  /// The probe session's assistant_error chat event, when the behavior names one: the session's chat log is where the
  /// dispatch layer writes a turn-level failure the run never launched for, so the run's log holds nothing.
  fn write_probe_chat_error(&self) -> io::Result<()> {
    if self.behavior.probe_chat_error.is_empty() {
      return Ok(());
    }
    let session = sessions_dir_in(&self.home).join(PROBE_SESSION);
    fs::create_dir_all(layout::data_dir(&session))?;
    fs::write(
      layout::chat_events_path(&session),
      event_line(&json!({
        "type": event_types::ASSISTANT_ERROR,
        "content": self.behavior.probe_chat_error,
        (event_types::QUOTA_EXHAUSTED): true,
      })),
    )
  }

  /// The request's `backend` field, appended to `bodies.log` beside the program as "KIND BACKEND-OR-UNSET", with
  /// " status_checks=VALUE" when the request sets that field. The tests read it to hold the switch to the backend each
  /// create and delegate request names, and to the status checks each probe create turns off.
  fn log_body_field(&self, kind: &str, request: &Value) -> io::Result<()> {
    let backend = request.get("backend").and_then(Value::as_str).unwrap_or("unset");
    let checks = request
      .get(event_types::STATUS_CHECKS)
      .map_or(String::new(), |value| format!(" {}={value}", event_types::STATUS_CHECKS));
    let mut log = OpenOptions::new().create(true).append(true).open(self.dir.join("bodies.log"))?;
    writeln!(log, "{kind} {backend}{checks}")
  }

  /// The request's `request_id`, appended to `request_ids.log`, one per line. The probe's turn-end checks stand down
  /// on the marker this id carries, so a test reads it to hold the switch's message to that contract.
  fn log_request_id(&self, request: &Value) -> io::Result<()> {
    let request_id =
      request.get(event_types::REQUEST_ID).and_then(Value::as_str).unwrap_or("unset");
    let mut log =
      OpenOptions::new().create(true).append(true).open(self.dir.join("request_ids.log"))?;
    writeln!(log, "{request_id}")
  }

  /// Whether the behavior leaves this request unanswered. The first `unanswered_count` requests to its route are, and
  /// each one counts in the state.
  fn leaves_unanswered(&self, method: &str, path: &str) -> bool {
    if !unanswered_route_matches(&self.behavior.unanswered_route, method, path) {
      return false;
    }
    let mut state = self.lock();
    if state.unanswered < self.behavior.unanswered_count {
      state.unanswered += 1;
      return true;
    }
    false
  }

  fn log_call(&self, method: &str, path: &str) -> io::Result<()> {
    let mut calls =
      OpenOptions::new().create(true).append(true).open(self.dir.join("calls.log"))?;
    writeln!(calls, "{method} {path}")
  }

  /// Whether the caller session's runs listing answers the run that `caller_run_kind` gives. The switch's caller check
  /// sends its run token as the bearer, so this route answers a run-token bearer; the stand-in does not check which run
  /// the token names.
  fn answers_caller_runs(&self, path: &str) -> bool {
    path.starts_with(CALLER_RUNS_PREFIX) && !self.behavior.caller_run_kind.is_empty()
  }

  /// The probe session's runs. The archive step's listing stalls once `archive_runs_delay_after` listings have been
  /// answered fast. The stall happens outside the lock, so the other requests still answer.
  fn run_listing(&self, path: &str) -> (u16, Value) {
    if self.answers_caller_runs(path) {
      let run =
        json!({"id": CALLER_RUN_ID, "kind": self.behavior.caller_run_kind, "state": "running"});
      return (200, json!({"items": [run], (paging::NEXT_CURSOR): null}));
    }
    let newest_first = path.contains("order=desc");
    if !newest_first {
      let listings = {
        let mut state = self.lock();
        state.run_listings += 1;
        state.run_listings
      };
      if listings > self.behavior.archive_runs_delay_after {
        thread::sleep(Duration::from_secs_f64(self.behavior.archive_runs_delay));
      }
    }
    let mut state = self.lock();
    let mut items: Vec<Value> =
      state.runs.iter().map(|run| json!({"id": run.id, "state": run.state})).collect();
    if newest_first {
      items.reverse();
    }
    // The run ends success after the first listing that follows its answer: that listing still shows it open, as a
    // turn that is still finishing does, so a stop sent in the meantime finds it open.
    if state.probe_answered {
      self.settle_probe_run(&mut state);
    }
    (200, json!({"items": items, (paging::NEXT_CURSOR): null}))
  }

  fn bootstrap(&self) -> Value {
    let reads = {
      let mut state = self.lock();
      state.bootstrap_reads += 1;
      state.bootstrap_reads
    };
    let mut messages = vec![
      json!({"role": "user", "content": "Reply with the single word HELLO.", "id": "probe-user"}),
    ];
    let mut draft = Value::Null;
    if reads > self.behavior.output_after_polls {
      if self.behavior.output == "message" {
        messages.push(json!({"role": "assistant", "content": "HELLO", "id": "probe-reply"}));
        self.lock().probe_answered = true;
      } else if self.behavior.output == "tool" {
        draft = json!({"role": "assistant", "content": "", "tools": [{"name": SHELL_TOOL}]});
        self.lock().probe_answered = true;
      }
    }
    json!({
      "messages": messages,
      (PENDING_DRAFT_FIELD): draft,
      (EVENT_COUNT_FIELD): messages.len(),
      (session_routes::OLDEST_MESSAGE_ORDINAL_FIELD): 0,
      (session_routes::HAS_MORE_FIELD): false,
    })
  }

  /// The probe run ends success once its answer is out, as a chat turn ends after its reply, or once its timed end has
  /// passed when the behavior sets one. A run that already ended keeps its state.
  fn settle_probe_run(&self, state: &mut State) {
    let due = if self.behavior.probe_run_ends_after_s > 0.0 {
      state
        .probe_sent_at
        .is_some_and(|sent| sent.elapsed().as_secs_f64() >= self.behavior.probe_run_ends_after_s)
    } else {
      self.behavior.probe_run_settles
    };
    if !due {
      return;
    }
    if let Some(run) = state.runs.iter_mut().find(|run| run.id == "probe-run")
      && !TERMINAL.contains(&run.state.as_str())
    {
      run.state = "success".to_string();
    }
  }

  fn cancel_probe_run(&self, run_id: &str) -> (u16, Value) {
    let mut state = self.lock();
    let Some(run) = state.runs.iter_mut().find(|run| run.id == run_id) else {
      return (404, json!({"detail": "run not found"}));
    };
    if self.behavior.cancel == "settles" && !TERMINAL.contains(&run.state.as_str()) {
      run.state = "interrupted".to_string();
    }
    (
      200,
      json!({(event_types::RUN_ID): run_id, (event_types::STOP_REQUESTED): true, "outcome": null}),
    )
  }

  /// The archive is refused while a run is unfinished. The follow-up run starts at the first archive, as the web reply
  /// nudge does after a turn. The answer waits `archive_delay` seconds first, outside the lock.
  fn archive_probe_session(&self, request: &Value) -> (u16, Value) {
    if request_id_missing(request) {
      return (422, json!({"detail": "request_id is required"}));
    }
    thread::sleep(Duration::from_secs_f64(self.behavior.archive_delay));
    let mut state = self.lock();
    if self.behavior.followup == "nudge" && !state.runs.iter().any(|run| run.id == "nudge-run") {
      state.runs.push(RunRecord { id: "nudge-run".to_string(), state: "running".to_string() });
    }
    if state.runs.iter().any(|run| !TERMINAL.contains(&run.state.as_str())) {
      return (409, json!({"detail": "a run of the session is unfinished"}));
    }
    (200, json!({"archived": [PROBE_SESSION]}))
  }

  fn delegation(
    &self,
    method: &str,
    path_and_query: &str,
    request: &Value,
  ) -> io::Result<(u16, Value)> {
    let path = path_and_query.split('?').next().unwrap_or_default();
    if method == "POST" && path == task_routes::DELEGATE_PATH {
      if self.behavior.delegate == "refused" {
        return Ok((400, json!({"detail": "backend router failed: no backend is available"})));
      }
      self.log_body_field("delegate", request)?;
      let task = self.start_task(string_field(request, REPO_PATH_FIELD)?)?;
      self.lock().task = Some(task);
      return Ok((
        200,
        json!({
          "session_id": CHILD_SESSION,
          PARENT_SESSION_ID: request["session_id"],
          (event_types::RUN_ID): TASK_RUN,
          "thread_id": TASK_RUN,
          "description": request["description"],
        }),
      ));
    }
    if method == "GET"
      && path == route::fill(session_routes::SESSION_BOOTSTRAP_PATH, &[CHILD_SESSION])
    {
      return Ok((200, self.task_bootstrap()));
    }
    if method == "GET" && path == route::fill(session_routes::SESSION_RUNS_PATH, &[CHILD_SESSION]) {
      return Ok(self.child_runs(path_and_query));
    }
    if method == "POST"
      && path == route::fill(task_routes::RUN_CANCEL_PATH, &[CHILD_SESSION, TASK_RUN])
    {
      let mut state = self.lock();
      let Some(task) = state.task.as_mut() else {
        return Ok((404, json!({"detail": "run not found"})));
      };
      if self.behavior.cancel == "settles"
        && !TERMINAL.contains(&task["state"].as_str().unwrap_or_default())
      {
        task["state"] = json!("interrupted");
      }
      return Ok((
        200,
        json!({(event_types::RUN_ID): TASK_RUN, (event_types::STOP_REQUESTED): true, "outcome": null}),
      ));
    }
    if method == "GET" && path == route::fill(session_routes::SESSION_RUNS_PATH, &[PARENT_SESSION])
    {
      return Ok((200, json!({"items": [], (paging::NEXT_CURSOR): null})));
    }
    if method == "POST" && path == route::fill(task_routes::SESSION_ARCHIVE_PATH, &[PARENT_SESSION])
    {
      return Ok((200, json!({"archived": [PARENT_SESSION]})));
    }
    Ok((404, json!({"detail": "not found"})))
  }

  /// The delegated session's runs, oldest first, or newest first when the query asks for `order=desc`. The first
  /// listing that is not newest first is the check's clear pass. The behavior's failover starts after that listing is
  /// answered, so the listing that follows the clear pass is the first to see it.
  fn child_runs(&self, path_and_query: &str) -> (u16, Value) {
    let newest_first = path_and_query.contains("order=desc");
    let mut state = self.lock();
    if let Some((status, body)) = &state.child_broken_answer {
      return (*status, body.clone());
    }
    if newest_first {
      self.settle_task(&mut state);
    }
    let mut items: Vec<Value> = state.task.iter().chain(state.failover.iter()).cloned().collect();
    if newest_first {
      items.reverse();
    } else {
      match self.behavior.failover_after_clear.as_str() {
        "running" => {
          let failover = failover_run(state.task.as_ref());
          state.failover = Some(failover);
        }
        "unreadable" => {
          state.child_broken_answer =
            Some((500, json!({"detail": "the session's runs cannot be read"})));
        }
        "garbled" => state.child_broken_answer = Some((200, json!("not a runs page"))),
        _ => {}
      }
    }
    (200, json!({"items": items, (paging::NEXT_CURSOR): null}))
  }

  /// The delegated session's bootstrap: the delegating user message, then the task run's assistant messages.
  fn task_bootstrap(&self) -> Value {
    let user = json!({"role": "user", "content": "delegated task", "id": "task-user"});
    let replies = (0..self.behavior.task_assistant_messages)
      .map(|_| json!({"role": "assistant", "content": "", "id": "task-reply"}));
    let messages: Vec<Value> = std::iter::once(user).chain(replies).collect();
    json!({
      "messages": messages,
      (PENDING_DRAFT_FIELD): Value::Null,
      (EVENT_COUNT_FIELD): messages.len(),
      (session_routes::OLDEST_MESSAGE_ORDINAL_FIELD): 0,
      (session_routes::HAS_MORE_FIELD): false,
    })
  }

  /// The delegated task ends success once its first command passed, as a script-run ends after its answer. Each
  /// newest-first listing counts, and the listing after `task_settles_after_reads` of them answers success. A task
  /// whose first command did not pass stays as its behavior says.
  fn settle_task(&self, state: &mut State) {
    if !self.behavior.task_settles || self.behavior.first_command != "ok" {
      return;
    }
    state.task_reads += 1;
    if state.task_reads <= self.behavior.task_settles_after_reads {
      return;
    }
    if let Some(task) = state.task.as_mut()
      && task["state"] == "running"
    {
      task["state"] = json!("success");
    }
  }

  /// The task's run record. A created worktree is a real worktree of the repository, as the server makes one. A task
  /// error goes to the run's event log, where the server writes its launch failures.
  fn start_task(&self, repo: &str) -> io::Result<Value> {
    let mut task = json!({
      "id": TASK_RUN,
      "state": self.behavior.task_state,
      (OBSERVATION_REPO_PATH): repo,
      (OBSERVATION_BRANCH_NAME): null,
      (OBSERVATION_WORKTREE_PATH): null,
    });
    if self.behavior.worktree == "created" {
      let worktree = self.home.join("worktrees/task-switch-check");
      fs::create_dir_all(self.home.join("worktrees"))?;
      let status = Command::new(GIT_PROGRAM)
        .args(["-C", repo, "worktree", "add", "-q", "-b", "charliebot/task-switch-check"])
        .arg(&worktree)
        .arg("main")
        .status()?;
      if !status.success() {
        return Err(io::Error::other(format!("git worktree add failed: {status}")));
      }
      task[OBSERVATION_BRANCH_NAME] = json!("charliebot/task-switch-check");
      task[OBSERVATION_WORKTREE_PATH] = json!(fs::canonicalize(&worktree)?.display().to_string());
    }
    // The run's record names a backend and its worktree. Its ended_at is set, so the switch's scan does not take
    // the stand-in's run for a live one after the check.
    let cwd = task[OBSERVATION_WORKTREE_PATH].as_str().unwrap_or(repo).to_string();
    let run_dir = layout::runs_dir(&sessions_dir_in(&self.home).join(CHILD_SESSION)).join(TASK_RUN);
    fs::create_dir_all(&run_dir)?;
    let metadata = json!({
      "id": TASK_RUN,
      "backend": "fake-backend",
      (ENDED_AT_FIELD): "2026-11-03T00:00:00Z",
      (OBSERVATION_WORKTREE_PATH): task[OBSERVATION_WORKTREE_PATH],
    });
    fs::write(layout::metadata_path(&run_dir), metadata.to_string())?;
    let mut events =
      task_event_lines(&self.behavior.first_command, &self.behavior.first_command_shape, &cwd)?;
    if !self.behavior.task_error.is_empty() {
      events.extend(event_line(&json!({"type": "error", "message": self.behavior.task_error})));
    }
    fs::write(run_dir.join(RUN_EVENTS_NAME), events)?;
    Ok(task)
  }
}

/// The failover run of the delegated task: a live run of the same session in the task's worktree, as a quota failure
/// starts it on another backend.
fn failover_run(task: Option<&Value>) -> Value {
  let task = task.expect("the task run is recorded before its failover run starts");
  json!({
    "id": FAILOVER_RUN,
    "state": "running",
    (OBSERVATION_REPO_PATH): task[OBSERVATION_REPO_PATH],
    (OBSERVATION_BRANCH_NAME): task[OBSERVATION_BRANCH_NAME],
    (OBSERVATION_WORKTREE_PATH): task[OBSERVATION_WORKTREE_PATH],
  })
}

/// Whether config.yaml of the home names `key` at its top level.
fn config_names_key(home: &Path, key: &str) -> io::Result<bool> {
  let config = fs::read_to_string(home.join(CONFIG_FILENAME))?;
  Ok(config.lines().any(|line| line.split_once(':').is_some_and(|(name, _)| name == key)))
}

/// A top-level section named `key`, appended to config.yaml as an edit another session makes to the shared config.
fn append_config_key(home: &Path, key: &str) -> io::Result<()> {
  let mut config = OpenOptions::new().append(true).open(home.join(CONFIG_FILENAME))?;
  writeln!(config, "{key}:\n  enabled: true")
}

/// The event lines of the stand-in's delegated run, in the dialect `shape` writes them. `claude` opens with the
/// init event and wraps the call and its result in assistant and user messages. `devin-export` and `devin-acp` open
/// with the session attach and write Devin's flat tool rows: the print/export rows carry the call's `workdir`, the
/// ACP rows an id and no workdir. `cwd` is the run's working directory, which the export rows name as `workdir`.
/// `none` writes the dialect's opening row alone.
fn task_event_lines(kind: &str, shape: &str, cwd: &str) -> io::Result<Vec<u8>> {
  let (shell, other) = match shape {
    "claude" => (event_types::SHELL_TOOL, event_types::READ_TOOL),
    "devin-export" | "devin-acp" => (event_types::DEVIN_SHELL_TOOL, "read_file"),
    other => return Err(io::Error::other(format!("no first command shape {other:?}"))),
  };
  if kind == "failed" && shape == "devin-export" {
    // The print/export tool_result carries no is_error, so the dialect cannot write a failed command.
    return Err(io::Error::other("the devin-export shape writes no failed first command"));
  }
  let mut lines = Vec::new();
  match shape {
    "claude" => lines.extend(event_line(&json!({"type": "system", "subtype": "init", "cwd": cwd}))),
    _ => lines.extend(event_line(&json!({
      "type": event_types::SESSION_ATTACHED,
      "session_id": "fake-devin-session",
    }))),
  }
  let (tool, is_error, output) = match kind {
    "none" => return Ok(lines),
    "ok" => (shell, false, "abc1234"),
    "ok-no-output" => (shell, false, ""),
    "failed" => (shell, true, "abc1234"),
    "not-command" => (other, false, "abc1234"),
    other => return Err(io::Error::other(format!("no first command kind {other:?}"))),
  };
  match shape {
    "claude" => {
      let call = json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "toolu_1", "name": tool, "input": {}},
      ]}});
      let result = json!({"type": "user", "message": {"content": [
        {
          "type": "tool_result",
          (event_types::TOOL_USE_ID): "toolu_1",
          "content": output,
          (event_types::IS_ERROR): is_error,
        },
      ]}});
      lines.extend(event_line(&call));
      lines.extend(event_line(&result));
    }
    "devin-export" => {
      let call =
        json!({"type": "tool_use", "name": tool, "input": {"command": "stand-in", "workdir": cwd}});
      let result =
        json!({"type": "tool_result", (event_types::TOOL_NAME): tool, "content": output});
      lines.extend(event_line(&call));
      lines.extend(event_line(&result));
    }
    "devin-acp" => {
      let call =
        json!({"type": "tool_use", "id": "call-1", "name": tool, "input": {"command": "stand-in"}});
      let result = json!({
        "type": "tool_result",
        (event_types::TOOL_USE_ID): "call-1",
        (event_types::TOOL_NAME): tool,
        "content": output,
        (event_types::IS_ERROR): is_error,
      });
      lines.extend(event_line(&call));
      lines.extend(event_line(&result));
    }
    _ => unreachable!("the shape was checked above"),
  }
  Ok(lines)
}

/// The server answers a message, an archive or a stop only with a request id.
fn request_id_missing(request: &Value) -> bool {
  request.get(event_types::REQUEST_ID).and_then(Value::as_str).is_none_or(str::is_empty)
}

fn string_field<'a>(request: &'a Value, name: &str) -> io::Result<&'a str> {
  request[name]
    .as_str()
    .ok_or_else(|| io::Error::other(format!("the request has no string {name}")))
}

/// Whether a request is one of the routes the behavior's `unanswered_route` names. An unknown name fails the test.
fn unanswered_route_matches(route: &str, method: &str, path: &str) -> bool {
  match route {
    "none" => false,
    "create" => method == "POST" && path == session_routes::SESSIONS_PATH,
    "message" => method == "POST" && MESSAGE_PATH.is_match(path),
    "runs" => method == "GET" && RUNS_LISTING.is_match(path),
    "delegated_runs" => {
      // The request target carries its query, which the listing's path does not.
      let listing = route::fill(session_routes::SESSION_RUNS_PATH, &[CHILD_SESSION]);
      method == "GET" && path.split('?').next() == Some(listing.as_str())
    }
    "bootstrap" => method == "GET" && path.ends_with("/bootstrap"),
    "delegate" => method == "POST" && path == task_routes::DELEGATE_PATH,
    "archive" => method == "POST" && path.ends_with("/archive"),
    other => panic!("the behavior names no unanswered route `{other}`"),
  }
}

fn write_response(stream: &mut TcpStream, status: u16, body: &Value) -> io::Result<()> {
  let data = serde_json::to_vec(body).map_err(io::Error::other)?;
  let reason =
    StatusCode::from_u16(status).map_err(io::Error::other)?.canonical_reason().unwrap_or("Unknown");
  write!(
    stream,
    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
    data.len()
  )?;
  stream.write_all(&data)
}
