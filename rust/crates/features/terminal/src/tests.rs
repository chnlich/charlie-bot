use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::Uri;
use axum::response::Response;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use charliebot_core::event_types::REQUEST_EXCEPTION_EVENT;
use charliebot_core::home;
use charliebot_core::run_token::{RUN_TOKEN_ENV, SESSION_ID_ENV};
use charliebot_core::test_support::{EventSink, install_events};
use charliebot_services::RuntimeHooks;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::{Error, Message};
use tracing::field::{Field, Visit};
use tracing::{Event, Level};

use crate::pty::{Grid, TermEnv};
use crate::{pty, register, terminal};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct ScopedEnv {
  _lock: MutexGuard<'static, ()>,
  original: Vec<(&'static str, Option<OsString>)>,
}

impl ScopedEnv {
  fn new(keys: &[&'static str]) -> ScopedEnv {
    let lock = ENV_LOCK.lock().expect("the test environment lock is not poisoned");
    let original = keys.iter().map(|key| (*key, std::env::var_os(key))).collect();
    ScopedEnv { _lock: lock, original }
  }

  fn set(&self, key: &'static str, value: Option<&OsStr>) {
    // SAFETY: `self._lock` holds `ENV_LOCK` while `self` lives, so no other `ScopedEnv` changes the environment
    // at the same time.
    unsafe {
      match value {
        Some(value) => std::env::set_var(key, value),
        None => std::env::remove_var(key),
      }
    }
  }
}

impl Drop for ScopedEnv {
  fn drop(&mut self) {
    for (key, value) in &self.original {
      // SAFETY: `self._lock` stays held while `drop` runs, since fields drop only after `Drop::drop` returns.
      unsafe {
        match value {
          Some(value) => std::env::set_var(key, value),
          None => std::env::remove_var(key),
        }
      }
    }
  }
}

struct TmuxCleanup {
  binary: PathBuf,
  socket_dir: PathBuf,
  armed: bool,
}

impl TmuxCleanup {
  fn new(binary: PathBuf, socket_dir: PathBuf) -> TmuxCleanup {
    TmuxCleanup { binary, socket_dir, armed: true }
  }

  fn disarm(&mut self) {
    self.armed = false;
  }
}

impl Drop for TmuxCleanup {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    match Command::new(&self.binary)
      .arg("-L")
      .arg("charliebot")
      .arg("kill-server")
      .env("TMUX_TMPDIR", &self.socket_dir)
      .env_remove("TMUX")
      .env_remove("CHARLIEBOT_SESSION_ID")
      .stdout(Stdio::null())
      .output()
    {
      Ok(output) if output.status.success() => {}
      Ok(output) => {
        eprintln!("tmux test cleanup failed: {}", String::from_utf8_lossy(&output.stderr).trim())
      }
      Err(error) => eprintln!("tmux test cleanup failed: {error}"),
    }
  }
}

#[test]
fn register_adds_the_terminal_websocket_route() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("features.terminal", register).unwrap();
  assert!(registry.websocket_match("/ws/terminal").is_some());
  assert!(registry.websocket_match("/ws/terminal/extra").is_none());
}

#[test]
fn terminal_ids_follow_the_profile_home() {
  let root = tempfile::tempdir().unwrap();
  let home_dir = root.path().join("operator-home");
  std::fs::create_dir(&home_dir).unwrap();
  let _env = ScopedEnv::new(&["HOME", home::CHARLIEBOT_HOME_ENV]);
  _env.set("HOME", Some(home_dir.as_os_str()));
  _env.set(home::CHARLIEBOT_HOME_ENV, None);
  assert_eq!(terminal::terminal_session_id().unwrap(), "terminal");
  assert_eq!(terminal::terminal_tmux_name("terminal"), "charliebot-terminal");

  _env.set(home::CHARLIEBOT_HOME_ENV, Some(OsStr::new("   ")));
  assert_eq!(terminal::terminal_session_id().unwrap(), "terminal");

  let profile = root.path().join("profile");
  _env.set(home::CHARLIEBOT_HOME_ENV, Some(profile.as_os_str()));
  let profile_id = terminal::terminal_session_id().unwrap();
  assert_eq!(profile_id, expected_terminal_id(&profile));
  assert_eq!(terminal::terminal_tmux_name(&profile_id), format!("charliebot-{profile_id}"));
  _env.set(home::CHARLIEBOT_HOME_ENV, Some(OsStr::new(&format!("{}/", profile.display()))));
  assert_eq!(terminal::terminal_session_id().unwrap(), profile_id);

  let second_profile = root.path().join("second-profile");
  _env.set(home::CHARLIEBOT_HOME_ENV, Some(second_profile.as_os_str()));
  let second_profile_id = terminal::terminal_session_id().unwrap();
  assert_ne!(profile_id, second_profile_id);
  assert_ne!(
    terminal::terminal_tmux_name(&profile_id),
    terminal::terminal_tmux_name(&second_profile_id)
  );
  assert!(terminal::terminal_tmux_name(&second_profile_id).starts_with("charliebot-terminal-"));

  _env.set(home::CHARLIEBOT_HOME_ENV, Some(OsStr::new("~/debug-profile")));
  assert_eq!(
    terminal::terminal_session_id().unwrap(),
    expected_terminal_id(&home_dir.join("debug-profile"))
  );
  _env.set(home::CHARLIEBOT_HOME_ENV, Some(OsStr::new("~/.charliebot")));
  assert_eq!(terminal::terminal_session_id().unwrap(), "terminal");
  _env.set(home::CHARLIEBOT_HOME_ENV, Some(OsStr::new("relative-profile")));
  assert_eq!(
    terminal::terminal_session_id().unwrap_err(),
    "CHARLIEBOT_HOME must be an absolute path or start with '~'; got 'relative-profile'"
  );
}

fn expected_terminal_id(home: &Path) -> String {
  let digest = Sha256::digest(home.to_string_lossy().as_bytes());
  let suffix = digest[..4].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
  format!("terminal-{suffix}")
}

#[test]
fn tmux_environment_filters_tmux_client_state() {
  let source = vec![
    (OsString::from("PATH"), OsString::from("/usr/bin")),
    (OsString::from("TMUX"), OsString::from("stale-tmux")),
    (OsString::from("TERM"), OsString::from("screen-256color")),
  ];
  let command_env = pty::filtered_env(source.clone(), TermEnv::Inherit);
  assert!(command_env.iter().all(|(key, _)| key != OsStr::new("TMUX")));

  let attach_env = pty::filtered_env(source, TermEnv::Replace);
  assert!(attach_env.iter().all(|(key, _)| key != OsStr::new("TMUX")));
  assert!(
    attach_env.iter().any(|(key, value)| key == OsStr::new("TERM") && value == "xterm-256color")
  );
}

/// The tmux shell is not an agent run: it inherits the operator's PATH, so `gh` resolves to the operator's gh, and it
/// carries no wrapper variable or token command.
#[test]
fn the_terminal_shell_environment_resolves_the_operators_gh() {
  let root = tempfile::tempdir().unwrap();
  let operator_bin = root.path().join("operator-bin");
  std::fs::create_dir(&operator_bin).unwrap();
  let operator_gh = operator_bin.join("gh");
  charliebot_shell_harness::write_executable(&operator_gh, "#!/bin/sh\n");
  let path = format!("{}:/usr/bin:/bin", operator_bin.display());
  let source = vec![
    (OsString::from("PATH"), OsString::from(&path)),
    (OsString::from("GH_TOKEN"), OsString::from("operator-token")),
  ];

  let shell_env = pty::filtered_env(source, TermEnv::Inherit);

  let vars: HashMap<&OsStr, &OsStr> =
    shell_env.iter().map(|(key, value)| (key.as_os_str(), value.as_os_str())).collect();
  assert_eq!(vars[OsStr::new("PATH")], OsStr::new(&path));
  assert_eq!(vars[OsStr::new("GH_TOKEN")], OsStr::new("operator-token"));
  assert!(!vars.contains_key(OsStr::new(charliebot_agents::gh_wrapper::WRAPPER_PATH_VAR)));
  assert!(!vars.contains_key(OsStr::new(charliebot_agents::gh_wrapper::TOKEN_COMMAND_VAR)));
  let resolved = std::env::split_paths(OsStr::new(&path))
    .map(|dir| dir.join("gh"))
    .find(|candidate| candidate.is_file());
  assert_eq!(resolved.as_deref(), Some(operator_gh.as_path()));
}

#[tokio::test]
#[ignore = "integration"]
async fn failed_tmux_session_reports_stderr_from_the_temporary_file() {
  let root = tempfile::tempdir().unwrap();
  let fake_bin = root.path().join("fake-bin");
  std::fs::create_dir(&fake_bin).unwrap();
  let fake_tmux = fake_bin.join("tmux");
  charliebot_shell_harness::write_executable(
    &fake_tmux,
    "#!/bin/sh
echo 'synthetic tmux stderr line' >&2
exit 1
",
  );

  let _env = ScopedEnv::new(&["PATH"]);
  _env.set("PATH", Some(fake_bin.as_os_str()));
  let error =
    pty::start_tmux_session("synthetic-session", root.path(), &[], &["/bin/true"], Grid::default())
      .await
      .unwrap_err();

  assert_eq!(error, "tmux new-session failed for synthetic-session: synthetic tmux stderr line");
}

#[tokio::test]
#[ignore = "integration"]
async fn tmux_session_and_pty_attachment_match_terminal_behavior() {
  let root = tempfile::tempdir().unwrap();
  let home_dir = root.path().join("operator-home");
  let profile = root.path().join("profile");
  let socket_dir = root.path().join("tmux-sockets");
  std::fs::create_dir(&home_dir).unwrap();
  std::fs::create_dir(&profile).unwrap();
  std::fs::create_dir(&socket_dir).unwrap();
  let _env = ScopedEnv::new(&[
    "HOME",
    home::CHARLIEBOT_HOME_ENV,
    "TMUX_TMPDIR",
    SESSION_ID_ENV,
    RUN_TOKEN_ENV,
  ]);
  _env.set("HOME", Some(home_dir.as_os_str()));
  _env.set(home::CHARLIEBOT_HOME_ENV, Some(profile.as_os_str()));
  _env.set("TMUX_TMPDIR", Some(socket_dir.as_os_str()));

  let binary = pty::tmux_binary().expect("tmux is installed for the integration test");
  let mut cleanup = TmuxCleanup::new(binary, socket_dir.clone());
  let session_id = terminal::terminal_session_id().unwrap();
  let session_name = terminal::terminal_tmux_name(&session_id);
  // An agent's process started the tmux server, so the server's environment names that agent's session and run.
  _env.set(SESSION_ID_ENV, Some(OsStr::new("agent-session")));
  _env.set(RUN_TOKEN_ENV, Some(OsStr::new("agent-token")));
  let by_agent = ["new-session", "-d", "-s", "by-agent", "sleep 60"].map(String::from);
  assert_eq!(pty::run_tmux(&by_agent).await.unwrap().0, 0);
  terminal::ensure_terminal_session(Grid::default()).await.unwrap();
  terminal::ensure_terminal_session(Grid::default()).await.unwrap();
  let end_agent = ["kill-session", "-t", "by-agent"].map(String::from);
  assert_eq!(pty::run_tmux(&end_agent).await.unwrap().0, 0);

  let (code, sessions) =
    pty::run_tmux(&["list-sessions".into(), "-F".into(), "#{session_name}".into()]).await.unwrap();
  assert_eq!(code, 0);
  assert_eq!(sessions.lines().collect::<Vec<_>>(), [session_name.as_str()]);
  let (code, history) = pty::run_tmux(&[
    "show-option".into(),
    "-t".into(),
    session_name.clone(),
    "history-limit".into(),
  ])
  .await
  .unwrap();
  assert_eq!(code, 0);
  assert!(history.contains("50000"));
  let (code, pane_env) = pty::run_tmux(&[
    "show-environment".into(),
    "-t".into(),
    session_name.clone(),
    "CHARLIEBOT_HOME".into(),
  ])
  .await
  .unwrap();
  assert_eq!(code, 0);
  assert!(pane_env.contains(&format!("CHARLIEBOT_HOME={}", profile.display())));
  // The pane's process can change directory after tmux acknowledges new-session.
  let (code, cwd) = tokio::time::timeout(Duration::from_secs(2), async {
    loop {
      let (code, cwd) = pty::run_tmux(&[
        "display-message".into(),
        "-p".into(),
        "-t".into(),
        session_name.clone(),
        "#{pane_current_path}".into(),
      ])
      .await
      .unwrap();
      if code != 0 || cwd.trim() == home_dir.to_string_lossy() {
        break (code, cwd);
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap();
  assert_eq!(code, 0);
  assert_eq!(cwd.trim(), home_dir.to_string_lossy());

  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = listener.local_addr().unwrap();
  let app = Router::new().route("/ws", get(test_socket));
  let server = tokio::spawn(async move {
    axum::serve(listener, app).await.unwrap();
  });
  let _server = AbortOnDrop(server);
  let stream = TcpStream::connect(address).await.unwrap();
  let (mut socket, _) =
    tokio_tungstenite::client_async(format!("ws://{address}/ws?cols=100&rows=30"), stream)
      .await
      .unwrap();
  send_command(&mut socket, "printf 'terminal-echo-%s\\n' \"$((6*7))\"\n").await;
  let output = receive_until(&mut socket, "terminal-echo-42").await;
  assert!(output.contains("terminal-echo-42"));

  let names_caller =
    format!("printf 'caller-<%s%s>\\n' \"${SESSION_ID_ENV}\" \"${RUN_TOKEN_ENV}\"\n");
  send_command(&mut socket, &names_caller).await;
  let output = receive_until(&mut socket, "caller-<>").await;
  assert!(output.contains("caller-<>"), "the user's shell names a session or a run: {output}");

  send_command(&mut socket, "tmux set-option status off; printf 'terminal-status-off-ready\\n'\n")
    .await;
  let output = receive_until(&mut socket, "terminal-status-off-ready").await;
  assert!(output.contains("terminal-status-off-ready"));

  // The connection's grid sets the pty's initial width: no pty_resize has been sent yet. The row count also
  // depends on whether tmux has reclaimed the status line at this point, so the width is the marker.
  send_command(&mut socket, "stty size | cut -d' ' -f2\n").await;
  let output = receive_until(&mut socket, "100").await;
  assert!(output.contains("100"));

  send_frame(&mut socket, json!({"type": "pty_resize", "cols": 120, "rows": 40})).await;
  tokio::time::sleep(Duration::from_millis(300)).await;
  send_command(&mut socket, "stty size\n").await;
  let output = receive_until(&mut socket, "40 120").await;
  assert!(output.contains("40 120"));

  let (code, _) = pty::run_tmux(&["kill-server".into()]).await.unwrap();
  assert_eq!(code, 0);
  assert!(receive_frame_until_exit(&mut socket).await);
  send_frame(&mut socket, json!({"type": "pty_input", "data": ""})).await;
  assert!(timeout(Duration::from_millis(100), socket.next()).await.is_err());
  send_frame(&mut socket, json!([])).await;
  let message =
    timeout(Duration::from_secs(5), socket.next()).await.expect("non-object JSON ends the handler");
  // The handler ends the transport without a close frame, so the client sees the reset rather than a Close message.
  assert!(
    matches!(message, Some(Err(Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)))),
    "uvicorn sends no close frame, observed {message:?}"
  );

  cleanup.disarm();
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
  fn drop(&mut self) {
    self.0.abort();
  }
}

async fn test_socket(upgrade: WebSocketUpgrade, uri: Uri) -> Response {
  let grid =
    Grid::from_query(uri.query().unwrap_or_default()).expect("the test query names a valid grid");
  upgrade.on_upgrade(move |socket| terminal::serve_attachment(socket, grid))
}

async fn send_frame(socket: &mut WebSocketStream<TcpStream>, value: Value) {
  socket.send(Message::Text(value.to_string().into())).await.unwrap();
}

async fn send_command(socket: &mut WebSocketStream<TcpStream>, command: &str) {
  send_frame(socket, json!({"type": "pty_input", "data": STANDARD.encode(command.as_bytes())}))
    .await;
}

async fn receive_until(socket: &mut WebSocketStream<TcpStream>, needle: &str) -> String {
  let mut output = String::new();
  loop {
    let message = timeout(Duration::from_secs(5), socket.next()).await.unwrap_or_else(|_| {
      panic!("PTY output arrives within five seconds; observed output: {output:?}")
    });
    let Some(Ok(Message::Text(text))) = message else {
      panic!("terminal WebSocket closed before output {needle:?}");
    };
    let frame: Value = serde_json::from_str(&text).unwrap();
    if frame.get("type") == Some(&json!("pty_output")) {
      let data = frame["data"].as_str().unwrap();
      output.push_str(&String::from_utf8_lossy(&STANDARD.decode(data).unwrap()));
    }
    if output.contains(needle) {
      return output;
    }
  }
}

async fn receive_frame_until_exit(socket: &mut WebSocketStream<TcpStream>) -> bool {
  loop {
    let message = timeout(Duration::from_secs(5), socket.next())
      .await
      .expect("PTY exit arrives within five seconds");
    let Some(Ok(Message::Text(text))) = message else {
      panic!("terminal WebSocket closed before its PTY exit frame");
    };
    let frame: Value = serde_json::from_str(&text).unwrap();
    if frame.get("type") == Some(&json!("pty_exit")) {
      return frame.get("error").is_none();
    }
  }
}

/// An event's fields as text, keyed by field name.
type EventFields = BTreeMap<String, String>;

/// Each event the test thread emits: its level and its fields as text, oldest first.
#[derive(Clone, Default)]
struct LevelledEvents(Arc<Mutex<Vec<(Level, EventFields)>>>);

impl LevelledEvents {
  /// The fields of each event at `level`.
  fn at(&self, level: Level) -> Vec<EventFields> {
    self
      .0
      .lock()
      .expect("the event recorder lock")
      .iter()
      .filter(|(recorded, _)| *recorded == level)
      .map(|(_, fields)| fields.clone())
      .collect()
  }
}

impl EventSink for LevelledEvents {
  fn event(&self, event: &Event<'_>) {
    let mut fields = BTreeMap::new();
    event.record(&mut FieldText(&mut fields));
    self.0.lock().expect("the event recorder lock").push((*event.metadata().level(), fields));
  }
}

struct FieldText<'a>(&'a mut EventFields);

impl Visit for FieldText<'_> {
  fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
    self.0.insert(field.name().to_string(), format!("{value:?}"));
  }
}

fn message_of(fields: &EventFields) -> &str {
  fields["message"].as_str()
}

/// Waits until the test thread has emitted an event at `level` whose message is `message`.
async fn wait_for_event(events: &LevelledEvents, level: Level, message: &str) {
  timeout(Duration::from_secs(5), async {
    while !events.at(level).iter().any(|fields| message_of(fields) == message) {
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  })
  .await
  .unwrap_or_else(|_| panic!("{level} {message} is logged within five seconds"));
}

/// Points the profile home and `PATH` at a scratch tree. The stub `tmux` comes first on `PATH`: it reports the
/// terminal session present and attaches by running `cat` on the pty, so the attachment relays with no tmux server.
fn stub_terminal_env(root: &Path) -> ScopedEnv {
  let home_dir = root.join("operator-home");
  let profile = root.join("profile");
  let stub_bin = root.join("stub-bin");
  std::fs::create_dir(&home_dir).unwrap();
  std::fs::create_dir(&profile).unwrap();
  std::fs::create_dir(&stub_bin).unwrap();
  charliebot_shell_harness::write_executable(
    &stub_bin.join("tmux"),
    "#!/bin/sh
for argument in \"$@\"; do
  if [ \"$argument\" = attach ]; then exec cat; fi
done
exit 0
",
  );
  let env = ScopedEnv::new(&["HOME", home::CHARLIEBOT_HOME_ENV, "PATH"]);
  let mut path = stub_bin.into_os_string();
  path.push(":");
  path.push(std::env::var_os("PATH").expect("the test runs with PATH set"));
  env.set("HOME", Some(home_dir.as_os_str()));
  env.set(home::CHARLIEBOT_HOME_ENV, Some(profile.as_os_str()));
  env.set("PATH", Some(path.as_os_str()));
  env
}

/// Connects a client to a loopback server whose only route is `serve_attachment`, the handler `/ws/terminal` uses.
async fn connect_attachment() -> (WebSocketStream<TcpStream>, AbortOnDrop) {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = listener.local_addr().unwrap();
  let app = Router::new().route("/ws", get(test_socket));
  let server = tokio::spawn(async move {
    axum::serve(listener, app).await.unwrap();
  });
  let stream = TcpStream::connect(address).await.unwrap();
  let (socket, _) =
    tokio_tungstenite::client_async(format!("ws://{address}/ws?cols=100&rows=30"), stream)
      .await
      .unwrap();
  (socket, AbortOnDrop(server))
}

#[tokio::test(flavor = "current_thread")]
async fn peer_reset_without_close_frame_is_logged_as_a_disconnect() {
  let root = tempfile::tempdir().unwrap();
  let _env = stub_terminal_env(root.path());
  let events = LevelledEvents::default();
  let _capture = install_events(Arc::new(events.clone()));
  let (socket, _server) = connect_attachment().await;

  // Dropping the socket ends the TCP stream without a close frame, which the server reads as the peer's reset.
  drop(socket);

  wait_for_event(&events, Level::DEBUG, "terminal_peer_reset").await;
  let disconnects = events
    .at(Level::INFO)
    .into_iter()
    .filter(|fields| message_of(fields) == "terminal_ws_disconnected");
  assert_eq!(disconnects.count(), 1, "the disconnect is logged at info level");
  assert!(
    events.at(Level::ERROR).is_empty(),
    "a peer reset is not logged at error level: {:?}",
    events.at(Level::ERROR)
  );
}

#[tokio::test(flavor = "current_thread")]
async fn other_attachment_errors_stay_at_error_level() {
  let root = tempfile::tempdir().unwrap();
  let _env = stub_terminal_env(root.path());
  let events = LevelledEvents::default();
  let _capture = install_events(Arc::new(events.clone()));
  let (mut socket, _server) = connect_attachment().await;

  // A binary frame is not a text frame, so the relay ends with its own error rather than a peer reset.
  socket.send(Message::Binary(vec![0_u8].into())).await.unwrap();

  wait_for_event(&events, Level::ERROR, REQUEST_EXCEPTION_EVENT).await;
  let errors = events.at(Level::ERROR);
  assert_eq!(errors.len(), 1, "the exception is logged once at error level: {errors:?}");
  assert_eq!(errors[0]["error"], "Expected a text WebSocket message");
  assert!(events.at(Level::DEBUG).iter().all(|fields| message_of(fields) != "terminal_peer_reset"));
}
