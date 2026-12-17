//! The shared opencode server and its turn ownership.

use charliebot_core::logging::AGENTS_LOG_TARGET;
#[cfg(test)]
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use anyhow::{Context, bail};
use charliebot_compat::http_client::Settings;
use charliebot_core::config::{BackendOption, sessions_dir_in};
use charliebot_core::home;
use charliebot_core::paths;
use charliebot_core::proc_status;
use charliebot_core::repo_root::REPO_ROOT_ENV;
use charliebot_core::run_token::{RUN_TOKEN_ENV, SESSION_ID_ENV};
use charliebot_services::backend::Env;
use charliebot_services::pages::package_directory;
use charliebot_services::served_tree::served_root;
use futures_util::StreamExt;
use memchr::memchr;
use nix::sys::signal::Signal;
use procfs::process::Process;
use regex::Regex;
use reqwest::{Client, Method};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::sync::watch::{self, Receiver, Sender};
use tokio::task::{Id, JoinHandle};
use tokio::time::Instant;
use uuid::Uuid;

use super::opencode_limits;
use super::options::model_overrides_config;
use super::protocol;
use super::relay::{self, ServerRecord, ServerRecordReadError, TurnRecord};

mod lifecycle;
mod turns;

use charliebot_agents::cli_base::apply_proxy_env;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_agents::transport::identity::{is_same_process, try_read_pid_stat};
use charliebot_agents::transport::kill::kill_owned_process_group;
use charliebot_agents::transport::spawn::{
  SpawnSetup, SpawnSpec, SpawnedChild, spawn_detached_files,
};
use charliebot_store::metadata::MetadataReadError;
use charliebot_store::run_records::{RunRecord, read_run_record_file};

const OUTPUT_TAIL_BYTES: usize = 64 * 1024;
static LISTEN_RE: OnceLock<Regex> = OnceLock::new();
static ACTIVE_TURNS: OnceLock<Mutex<HashMap<u32, Weak<Turn>>>> = OnceLock::new();

type AdoptedRun = (RunRecord, PathBuf, TurnRecord);
type AdoptionGroup = (ServerRecord, PathBuf, Vec<AdoptedRun>);

/// The executable and fixed arguments that start the opencode 2.0 binary.
#[derive(Clone, Debug)]
pub struct OpenCodeProgram {
  pub program: PathBuf,
  pub args: Vec<OsString>,
  pub display: PathBuf,
}

/// The process inputs for the shared opencode server.
#[derive(Clone, Debug)]
pub struct OpenCodeHost {
  pub program: OpenCodeProgram,
  /// The directory whose `web/` tree holds the hook scripts: the served web root of the server process.
  pub web_root: PathBuf,
  pub profile_home: PathBuf,
  pub extra_env: Env,
}

impl OpenCodeHost {
  /// The host resolved from the CharlieBot process environment: the server binary and the served web root.
  pub fn from_process() -> anyhow::Result<Self> {
    let home_dir = paths::process_home().context("HOME must be set for the opencode backend")?;
    let root = PathBuf::from(home_dir);
    let binary = root.join(".opencode").join("bin").join("opencode");
    let profile_home = home::charliebot_home_dir().map_err(anyhow::Error::new)?;
    let repo_root = std::env::var_os(REPO_ROOT_ENV)
      .map(PathBuf::from)
      .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../.."));
    let web_root = served_root(&repo_root)
      .context("the served web root must resolve for the opencode backend")?;
    Ok(Self {
      program: OpenCodeProgram { program: binary.clone(), args: Vec::new(), display: binary },
      web_root,
      profile_home,
      extra_env: Env::new(),
    })
  }

  /// The host built around an injected program, as the fake server tests do. `web_root` holds the hook scripts.
  pub fn with_program(
    program: PathBuf,
    args: Vec<OsString>,
    display: PathBuf,
    web_root: PathBuf,
    profile_home: PathBuf,
    extra_env: Env,
  ) -> Self {
    Self { program: OpenCodeProgram { program, args, display }, web_root, profile_home, extra_env }
  }

  /// The shell hook used by each session command to enter its CharlieBot cgroup.
  pub fn join_script(&self) -> PathBuf {
    package_directory(&self.web_root, "backends.opencode").join("cgroup_join.sh")
  }

  pub fn store_dir(&self) -> PathBuf {
    self.profile_home.join(home::OPENCODE_DIR_NAME)
  }

  pub fn data_dir(&self) -> PathBuf {
    self.store_dir().join(home::OPENCODE_XDG_DATA_DIR_NAME)
  }

  pub fn state_dir(&self) -> PathBuf {
    self.store_dir().join(home::OPENCODE_XDG_STATE_DIR_NAME)
  }

  pub fn cache_dir(&self) -> PathBuf {
    self.store_dir().join("cache")
  }
}

/// The opencode manager timeouts. Tests pass short values to exercise each wait path.
#[derive(Clone, Copy, Debug)]
pub struct ServerTimeouts {
  pub start: Duration,
  pub stop: Duration,
  pub stream_exit_grace: Duration,
  pub idle_exit: Duration,
  pub heavy_check: Duration,
  pub heavy_rss_mb: f64,
  #[cfg(test)]
  pub heavy_rss_override: Option<f64>,
  pub interrupt_settle: Duration,
}

impl Default for ServerTimeouts {
  fn default() -> Self {
    Self {
      start: opencode_limits::OPENCODE_SERVER_START_TIMEOUT,
      stop: opencode_limits::OPENCODE_SERVER_STOP_TIMEOUT,
      stream_exit_grace: opencode_limits::OPENCODE_STREAM_EXIT_GRACE,
      idle_exit: opencode_limits::OPENCODE_SERVER_IDLE_EXIT_SECONDS,
      heavy_check: opencode_limits::OPENCODE_SERVER_HEAVY_CHECK_SECONDS,
      heavy_rss_mb: opencode_limits::OPENCODE_SERVER_HEAVY_RSS_MB,
      #[cfg(test)]
      heavy_rss_override: None,
      interrupt_settle: opencode_limits::OPENCODE_INTERRUPT_SETTLE_TIMEOUT,
    }
  }
}

/// The server's headless policy, with the `providers` block of the options' context limits. CharlieBot has no path to
/// approve interactive requests.
pub fn headless_config(options: &[BackendOption]) -> anyhow::Result<Value> {
  let mut config = json!({
    "permission": {
      "*": "allow",
      "question": "deny",
      "subagent": "deny",
      "opencode_session_move": "deny"
    },
    "shell": "bash",
    "default_agent": "charliebot",
    "agent": {"charliebot": {"mode": "primary"}}
  });
  config
    .as_object_mut()
    .expect("the headless config is a JSON object")
    .extend(model_overrides_config(options)?);
  Ok(config)
}

/// How this server came to own a turn. Each origin fixes the duties the turn carries: who holds its directory claim,
/// where its events arrive, and whether the process that pinned it is known.
enum TurnOrigin {
  /// A run this server started and claimed, whose raw-log relay owns its events.
  RelayClaimed,
  /// A live run adopted from its record on disk, with the start time of the process that pinned it.
  Adopted { process_start: String },
  /// A control-stream turn driven over HTTP, which receives the server's events itself.
  #[cfg(test)]
  Control,
}

impl TurnOrigin {
  /// Whether this turn holds its directory claim, which finishing releases.
  fn holds_claim(&self) -> bool {
    matches!(self, TurnOrigin::RelayClaimed)
  }

  /// Whether this turn's events arrive through the raw-log relay rather than the control stream.
  fn relays_events(&self) -> bool {
    match self {
      TurnOrigin::RelayClaimed | TurnOrigin::Adopted { .. } => true,
      #[cfg(test)]
      TurnOrigin::Control => false,
    }
  }

  /// Whether finishing this turn interrupts the run it pins.
  fn interrupts_on_finish(&self) -> bool {
    !matches!(self, TurnOrigin::Adopted { .. })
  }

  /// The start time of the process that pinned this turn, when it was adopted.
  fn pinned_start(&self) -> Option<&str> {
    match self {
      TurnOrigin::RelayClaimed => None,
      TurnOrigin::Adopted { process_start } => Some(process_start),
      #[cfg(test)]
      TurnOrigin::Control => None,
    }
  }
}

/// One turn's claim on an opencode session.
pub struct Turn {
  pub session_id: String,
  pub directory: String,
  process_id: u32,
  server: Weak<OpenCodeServer>,
  origin: TurnOrigin,
  cleanup_shells: bool,
  #[cfg(test)]
  events: Mutex<VecDeque<TurnEvent>>,
  #[cfg(test)]
  ready: Notify,
  finished: AtomicBool,
}

#[derive(Debug)]
#[cfg(test)]
pub(crate) enum TurnEvent {
  Event(Value),
}

impl Turn {
  #[cfg(test)]
  fn push(&self, event: TurnEvent) {
    self.events.lock().expect("opencode turn queue is not poisoned").push_back(event);
    self.ready.notify_one();
  }

  #[cfg(test)]
  pub(crate) async fn next_event(&self) -> TurnEvent {
    loop {
      let notified = self.ready.notified();
      if let Some(event) =
        self.events.lock().expect("opencode turn queue is not poisoned").pop_front()
      {
        return event;
      }
      notified.await;
    }
  }

  /// The turn's finish, which unregisters the turn and runs its session cleanup.
  pub async fn finish(&self) -> anyhow::Result<()> {
    self.finish_inner(self.origin.interrupts_on_finish()).await
  }

  async fn finish_for_stop(&self) -> anyhow::Result<()> {
    self.finish_inner(false).await
  }

  async fn finish_inner(&self, interrupt: bool) -> anyhow::Result<()> {
    if self.finished.swap(true, Ordering::AcqRel) {
      return Ok(());
    }
    let active = ACTIVE_TURNS.get_or_init(|| Mutex::new(HashMap::new()));
    active.lock().expect("opencode active turn map is not poisoned").remove(&self.process_id);
    let Some(server) = self.server.upgrade() else {
      return Ok(());
    };
    let turn_steps = if !server.process_alive() {
      tracing::info!(target: AGENTS_LOG_TARGET, session_id = %self.session_id, "opencode_turn_end_steps_skipped");
      Ok(())
    } else {
      async {
        if interrupt {
          server.interrupt(&self.session_id).await?;
        }
        if self.cleanup_shells {
          server.delete_shells(&self.session_id, &self.directory).await?;
        }
        Ok(())
      }
      .await
    };
    server.unregister(self);
    let release =
      if self.origin.holds_claim() { server.release_claim(&self.directory).await } else { Ok(()) };
    match (turn_steps, release) {
      (Err(error), Err(release_error)) => {
        tracing::error!(
          target: AGENTS_LOG_TARGET,
          directory = %self.directory,
          error = %release_error,
          "opencode_release_failed_during_turn_cleanup"
        );
        Err(error)
      }
      (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
      (Ok(()), Ok(())) => Ok(()),
    }
  }
}

struct ServerProcess {
  pid: u32,
  pid_start: String,
  exit: Receiver<Option<Result<i32, String>>>,
  base_url: Mutex<Option<String>>,
  client: Mutex<Option<Client>>,
  password: String,
  record_path: PathBuf,
  log_path: PathBuf,
  adopted: bool,
}

impl ServerProcess {
  fn alive(&self) -> bool {
    self.exit.borrow().is_none()
  }

  fn client(&self) -> anyhow::Result<(Client, String)> {
    let client = self.client.lock().expect("opencode HTTP client mutex is not poisoned").clone();
    let url = self.base_url.lock().expect("opencode server URL mutex is not poisoned").clone();
    Ok((
      client.context("opencode server client is not ready")?,
      url.context("opencode server URL is not ready")?,
    ))
  }

  fn tail_text(&self) -> String {
    let mut file = match File::open(&self.log_path) {
      Ok(file) => file,
      Err(error) => {
        tracing::debug!(target: AGENTS_LOG_TARGET, path = %self.log_path.display(), error = %error, "opencode_log_tail_unavailable");
        return String::new();
      }
    };
    let length = match file.metadata() {
      Ok(metadata) => metadata.len(),
      Err(error) => {
        tracing::debug!(target: AGENTS_LOG_TARGET, path = %self.log_path.display(), error = %error, "opencode_log_tail_unavailable");
        return String::new();
      }
    };
    let start = length.saturating_sub(OUTPUT_TAIL_BYTES as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
      tracing::debug!(target: AGENTS_LOG_TARGET, path = %self.log_path.display(), "opencode_log_tail_seek_failed");
      return String::new();
    }
    let mut bytes = Vec::with_capacity((length - start) as usize);
    if file.read_to_end(&mut bytes).is_err() {
      tracing::debug!(target: AGENTS_LOG_TARGET, path = %self.log_path.display(), "opencode_log_tail_read_failed");
      return String::new();
    }
    String::from_utf8_lossy(&bytes).trim().to_string()
  }
}

/// One opencode process, its HTTP API, event stream, and active turns.
pub struct OpenCodeServer {
  pool: Weak<OpenCodeServerPool>,
  proxy_url: Option<String>,
  start_lock: tokio::sync::Mutex<()>,
  release_lock: tokio::sync::Mutex<()>,
  state: Mutex<ServerState>,
}

struct ServerState {
  process: Option<Arc<ServerProcess>>,
  turns: HashMap<String, Arc<Turn>>,
  claims: HashMap<String, usize>,
  pending: HashMap<String, usize>,
  settled: HashMap<String, Arc<Notify>>,
  connected: Option<Receiver<bool>>,
  connected_tx: Option<Sender<bool>>,
  reader_done: Option<Receiver<Option<String>>>,
  reader_done_tx: Option<Sender<Option<String>>>,
  version: Option<String>,
  stopping: bool,
  adopted: bool,
  tasks: Vec<JoinHandle<()>>,
  idle: Option<JoinHandle<()>>,
  #[cfg(test)]
  test_start_observation: Option<(String, Arc<Mutex<Vec<usize>>>)>,
  #[cfg(test)]
  test_heavy_check_count: usize,
  #[cfg(test)]
  test_heavy_shutdown_gate: Option<(Arc<AtomicBool>, Arc<Notify>)>,
  #[cfg(test)]
  test_release_claim_gate: Option<(Arc<Notify>, Arc<Notify>)>,
  #[cfg(test)]
  test_idle_release_lock_waiting: Option<Arc<Notify>>,
}

impl OpenCodeServer {
  fn new(pool: Arc<OpenCodeServerPool>, proxy_url: Option<String>) -> Self {
    Self {
      pool: Arc::downgrade(&pool),
      proxy_url,
      start_lock: tokio::sync::Mutex::new(()),
      release_lock: tokio::sync::Mutex::new(()),
      state: Mutex::new(ServerState {
        process: None,
        turns: HashMap::new(),
        claims: HashMap::new(),
        pending: HashMap::new(),
        settled: HashMap::new(),
        connected: None,
        connected_tx: None,
        reader_done: None,
        reader_done_tx: None,
        version: None,
        stopping: false,
        adopted: false,
        tasks: Vec::new(),
        idle: None,
        #[cfg(test)]
        test_start_observation: None,
        #[cfg(test)]
        test_heavy_check_count: 0,
        #[cfg(test)]
        test_heavy_shutdown_gate: None,
        #[cfg(test)]
        test_release_claim_gate: None,
        #[cfg(test)]
        test_idle_release_lock_waiting: None,
      }),
    }
  }

  pub fn process_alive(&self) -> bool {
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .process
      .as_ref()
      .is_some_and(|process| process.alive())
  }

  pub fn pid(&self) -> Option<u32> {
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .process
      .as_ref()
      .map(|process| process.pid)
  }

  pub(crate) fn record_name(&self) -> anyhow::Result<String> {
    let process = self.process()?;
    relay::server_record_name(&process.record_path)
  }

  pub(crate) fn failure_reason(&self) -> Option<String> {
    let (process, stream_reason) = {
      let state = self.state.lock().expect("opencode server state mutex is not poisoned");
      (state.process.clone(), state.reader_done.as_ref().and_then(|done| done.borrow().clone()))
    };
    let process = process?;
    // The event reader records why the stream ended after giving the process its exit grace, so that reason already
    // carries the exit code when the process died. When the server loses its stream while running, the stop that
    // follows also reaps the process. Preferring the raw exit status here would report that kill instead of the loss.
    if let Some(reason) = stream_reason {
      return Some(reason);
    }
    match process.exit.borrow().clone() {
      Some(Ok(code)) => {
        Some(format!("opencode serve exited with code {code}: {}", process.tail_text()))
      }
      Some(Err(error)) => Some(format!("opencode serve wait failed: {error}")),
      None => None,
    }
  }

  pub(crate) async fn failure_reason_after_stream_end(&self) -> Option<String> {
    let process =
      self.state.lock().expect("opencode server state mutex is not poisoned").process.clone()?;
    if !is_same_process(process.pid, &process.pid_start) {
      return match wait_exit(&process).await {
        Ok(_) => self.failure_reason(),
        Err(error) => Some(format!("opencode serve wait failed: {error}")),
      };
    }
    let reader_done =
      self.state.lock().expect("opencode server state mutex is not poisoned").reader_done.clone();
    if let Some(mut reader_done) = reader_done
      && reader_done.borrow().is_none()
    {
      match tokio::time::timeout(Duration::from_secs(1), reader_done.changed()).await {
        Ok(Ok(())) | Err(_) => {}
        Ok(Err(error)) => {
          tracing::warn!(target: AGENTS_LOG_TARGET, error = %error, "opencode_reader_done_wait_failed");
        }
      }
    }
    self.failure_reason()
  }

  /// The server environment built from CharlieBot's environment and the profile store paths.
  pub fn server_env(&self, password: &str) -> anyhow::Result<Env> {
    self.server_env_from(std::env::vars().collect::<Env>(), password)
  }

  pub(crate) fn server_env_from(&self, mut env: Env, password: &str) -> anyhow::Result<Env> {
    let host = self.pool()?.host.clone();
    env.remove(RUN_TOKEN_ENV);
    env.remove(SESSION_ID_ENV);
    env.extend(self.pool()?.host.extra_env.clone());
    env.insert(home::CHARLIEBOT_HOME_ENV.to_string(), host.profile_home.display().to_string());
    env.insert(paths::XDG_DATA_HOME_ENV.to_string(), host.data_dir().display().to_string());
    env.insert(protocol::XDG_STATE_HOME_VAR.to_string(), host.state_dir().display().to_string());
    env.insert(protocol::XDG_CACHE_HOME_VAR.to_string(), host.cache_dir().display().to_string());
    env.insert("OPENCODE_SERVER_PASSWORD".to_string(), password.to_string());
    env.insert(
      protocol::CONFIG_CONTENT_VAR.to_string(),
      headless_config(&self.pool()?.recorded_options())?.to_string(),
    );
    env.insert("OPENCODE_DISABLE_FFF".to_string(), "1".to_string());
    if let Some(proxy_url) = &self.proxy_url {
      apply_proxy_env(&mut env, proxy_url);
    }
    Ok(env)
  }

  #[cfg(test)]
  pub(crate) fn dispatch_test_event(self: &Arc<Self>, event: Value) {
    self.dispatch(event);
  }

  #[cfg(test)]
  pub(crate) fn add_pending_test(&self, session_id: &str) {
    self.add_pending(session_id);
  }

  #[cfg(test)]
  pub(crate) fn turn_count_test(&self) -> usize {
    self.state.lock().expect("opencode server state mutex is not poisoned").turns.len()
  }

  #[cfg(test)]
  pub(crate) fn observe_claim_before_start_test(&self, directory: &str) -> Arc<Mutex<Vec<usize>>> {
    let observed = Arc::new(Mutex::new(Vec::new()));
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .test_start_observation = Some((directory.to_string(), Arc::clone(&observed)));
    observed
  }

  #[cfg(test)]
  pub(crate) fn claim_count_test(&self, directory: &str) -> usize {
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .claims
      .get(directory)
      .copied()
      .unwrap_or(0)
  }

  #[cfg(test)]
  pub(crate) async fn claim_test(&self, directory: &str) {
    self.claim(directory).await;
  }

  #[cfg(test)]
  pub(crate) async fn release_claim_test(self: &Arc<Self>, directory: &str) -> anyhow::Result<()> {
    self.release_claim(directory).await
  }

  #[cfg(test)]
  pub(crate) fn process_rss_mb_test(pid: u32) -> anyhow::Result<f64> {
    process_rss_mb(pid)
  }

  #[cfg(test)]
  pub(crate) fn heavy_check_count_test(&self) -> usize {
    self.state.lock().expect("opencode server state mutex is not poisoned").test_heavy_check_count
  }

  #[cfg(test)]
  pub(crate) fn pause_heavy_shutdown_test(&self) -> (Arc<AtomicBool>, Arc<Notify>) {
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .test_heavy_shutdown_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    (entered, release)
  }

  #[cfg(test)]
  pub(crate) fn pause_release_claim_test(&self) -> (Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .test_release_claim_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    (entered, release)
  }

  #[cfg(test)]
  pub(crate) fn observe_idle_release_lock_test(&self) -> Arc<Notify> {
    let waiting = Arc::new(Notify::new());
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .test_idle_release_lock_waiting = Some(Arc::clone(&waiting));
    waiting
  }

  #[cfg(test)]
  fn observe_start_claims_test(&self) {
    let state = self.state.lock().expect("opencode server state mutex is not poisoned");
    if let Some((directory, observed)) = &state.test_start_observation {
      observed
        .lock()
        .expect("opencode start observation is not poisoned")
        .push(state.claims.get(directory).copied().unwrap_or(0));
    }
  }

  #[cfg(test)]
  async fn wait_heavy_shutdown_gate_test(&self) {
    let gate = self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .test_heavy_shutdown_gate
      .clone();
    if let Some((entered, release)) = gate {
      entered.store(true, Ordering::Release);
      release.notified().await;
    }
  }

  #[cfg(test)]
  async fn wait_release_claim_gate_test(&self) {
    let gate = self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .test_release_claim_gate
      .clone();
    if let Some((entered, release)) = gate {
      entered.notify_one();
      release.notified().await;
    }
  }

  #[cfg(test)]
  fn signal_idle_release_lock_waiting_test(&self) {
    if let Some(waiting) = self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .test_idle_release_lock_waiting
      .clone()
    {
      waiting.notify_one();
    }
  }
}

/// The finish of the turn whose pinned process is *pid*, when it has registered its session.
pub(crate) async fn finish_active_turn(pid: u32) -> anyhow::Result<()> {
  let turn = ACTIVE_TURNS
    .get_or_init(|| Mutex::new(HashMap::new()))
    .lock()
    .expect("opencode active turn map is not poisoned")
    .get(&pid)
    .and_then(Weak::upgrade);
  if let Some(turn) = turn {
    match &turn.origin {
      TurnOrigin::Adopted { .. } => {
        if let Some(server) = turn.server.upgrade() {
          server.interrupt(&turn.session_id).await?;
        }
      }
      TurnOrigin::RelayClaimed => turn.finish_for_stop().await?,
      #[cfg(test)]
      TurnOrigin::Control => turn.finish().await?,
    }
  }
  Ok(())
}

async fn read_events(
  process: Arc<ServerProcess>,
  connected: Sender<bool>,
  server: Weak<OpenCodeServer>,
) -> String {
  let result = async {
    let (client, base_url) = process.client().context("opening opencode event stream client")?;
    let response = client
      .get(format!("{base_url}/api/event"))
      .basic_auth("opencode", Some(&process.password))
      .send()
      .await?
      .error_for_status()?;
    let mut stream = response.bytes_stream();
    let mut pending = Vec::new();
    let mut search_from = 0;
    while let Some(chunk) = stream.next().await {
      let chunk = chunk?;
      pending.extend_from_slice(&chunk);
      visit_complete_lines(&mut pending, &mut search_from, |line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(data) = line.strip_prefix(b"data:") {
          let event = serde_json::from_slice::<Value>(data)?;
          if event.get("type").and_then(Value::as_str) == Some(protocol::SERVER_CONNECTED) {
            let _ = connected.send(true);
          }
          if let Some(server) = server.upgrade() {
            server.dispatch(event);
          }
        }
        Ok(())
      })?;
    }
    Ok::<String, anyhow::Error>("opencode event stream closed".to_string())
  }
  .await;
  let mut reason = match result {
    Ok(reason) => reason,
    Err(error) => format!("opencode event stream failed: {error}"),
  };
  let grace = server
    .upgrade()
    .and_then(|server| server.timeouts().ok())
    .map_or(Duration::ZERO, |timeouts| timeouts.stream_exit_grace);
  if process.alive() && grace > Duration::ZERO {
    let _ = tokio::time::timeout(grace, wait_exit(&process)).await;
  }
  if let Some(Ok(code)) = process.exit.borrow().clone() {
    reason = format!("opencode serve exited with code {code}: {}", process.tail_text());
  }
  reason
}

/// A single visit over each complete line, which then removes their shared prefix once per response chunk, without
/// rescanning or shifting the unread suffix for every line.
fn visit_complete_lines(
  pending: &mut Vec<u8>,
  search_from: &mut usize,
  mut visit: impl FnMut(&[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
  let mut line_start = 0;
  while let Some(relative) = memchr(b'\n', &pending[*search_from..]) {
    let index = *search_from + relative;
    visit(&pending[line_start..index])?;
    line_start = index + 1;
    *search_from = line_start;
  }
  if line_start > 0 {
    pending.drain(..line_start);
  }
  *search_from = pending.len();
  Ok(())
}

async fn wait_exit(process: &ServerProcess) -> anyhow::Result<i32> {
  let mut exit = process.exit.clone();
  loop {
    if let Some(result) = exit.borrow().clone() {
      return result.map_err(anyhow::Error::msg);
    }
    exit.changed().await.context("opencode serve exit channel closed")?;
  }
}

async fn abort_and_join(task: JoinHandle<()>, current: Option<Id>) {
  if current == Some(task.id()) {
    return;
  }
  if !task.is_finished() {
    task.abort();
  }
  if let Err(error) = task.await
    && !error.is_cancelled()
  {
    tracing::warn!(target: AGENTS_LOG_TARGET, error = %error, "opencode_server_task_join_failed");
  }
}

fn process_rss_mb(pid: u32) -> anyhow::Result<f64> {
  let process = Process::new(i32::try_from(pid).context("the process id fits a pid_t")?)
    .with_context(|| format!("reading resident memory for opencode process {pid}"))?;
  let status = process
    .status()
    .with_context(|| format!("reading resident memory for opencode process {pid}"))?;
  let value_kb = status.vmrss.context("opencode process status has no VmRSS field")?;
  // `VmRSS` counts kilobytes.
  Ok(value_kb as f64 / 1024.0)
}

fn round_rss(rss_mb: f64) -> f64 {
  (rss_mb * 10.0).round() / 10.0
}

/// The shared server registry, keyed by a backend option's proxy URL.
pub struct OpenCodeServerPool {
  pub(super) host: OpenCodeHost,
  pub(super) timeouts: ServerTimeouts,
  pub(super) servers: Mutex<HashMap<Option<String>, Arc<OpenCodeServer>>>,
  pub(super) adopted: Mutex<HashMap<String, Arc<OpenCodeServer>>>,
  pub(super) adoption_lock: Mutex<()>,
  pub(super) adoption_complete: AtomicBool,
  /// The backend options of the config the latest launch was built from. A shared server reads them when it starts.
  pub(super) options: Mutex<Vec<BackendOption>>,
}

impl OpenCodeServerPool {
  pub fn new(host: OpenCodeHost, timeouts: ServerTimeouts) -> Arc<Self> {
    Arc::new(Self {
      host,
      timeouts,
      servers: Mutex::new(HashMap::new()),
      adopted: Mutex::new(HashMap::new()),
      adoption_lock: Mutex::new(()),
      adoption_complete: AtomicBool::new(false),
      options: Mutex::new(Vec::new()),
    })
  }

  /// The store of the backend options from a launch's config, kept for the next start of a shared server.
  pub fn record_options(&self, options: &[BackendOption]) {
    *self.options.lock().expect("opencode options mutex is not poisoned") = options.to_vec();
  }

  pub(super) fn recorded_options(&self) -> Vec<BackendOption> {
    self.options.lock().expect("opencode options mutex is not poisoned").clone()
  }

  /// The server shared by every turn with this proxy URL.
  pub fn server_for(self: &Arc<Self>, proxy_url: Option<String>) -> Arc<OpenCodeServer> {
    let mut servers = self.servers.lock().expect("opencode server pool mutex is not poisoned");
    Arc::clone(
      servers
        .entry(proxy_url.clone())
        .or_insert_with(|| Arc::new(OpenCodeServer::new(Arc::clone(self), proxy_url))),
    )
  }

  /// The stop of every server in this pool, run after its owner finishes the test or process.
  pub async fn stop_all(&self) -> anyhow::Result<()> {
    let mut servers = self
      .servers
      .lock()
      .expect("opencode server pool mutex is not poisoned")
      .values()
      .cloned()
      .collect::<Vec<_>>();
    servers.extend(
      self.adopted.lock().expect("opencode adopted server mutex is not poisoned").values().cloned(),
    );
    for server in servers {
      server.stop().await?;
    }
    Ok(())
  }

  #[cfg(test)]
  pub(crate) fn adopted_servers_test(&self) -> Vec<Arc<OpenCodeServer>> {
    self
      .adopted
      .lock()
      .expect("opencode adopted server mutex is not poisoned")
      .values()
      .cloned()
      .collect()
  }

  #[cfg(test)]
  pub(crate) async fn abandon_for_restart_test(&self) {
    let servers = self
      .servers
      .lock()
      .expect("opencode server pool mutex is not poisoned")
      .values()
      .cloned()
      .collect::<Vec<_>>();
    for server in servers {
      let (tasks, idle) = {
        let mut state = server.state.lock().expect("opencode server state mutex is not poisoned");
        state.stopping = true;
        (std::mem::take(&mut state.tasks), state.idle.take())
      };
      if let Some(idle) = idle {
        abort_and_join(idle, tokio::task::try_id()).await;
      }
      for task in tasks {
        abort_and_join(task, tokio::task::try_id()).await;
      }
    }
  }

  /// The registration of every live relay on its original serve, before that process's control event stream opens.
  pub fn adopt_existing(self: &Arc<Self>) -> anyhow::Result<()> {
    if self.adoption_complete.load(Ordering::Acquire) {
      return Ok(());
    }
    let _guard = self.adoption_lock.lock().expect("opencode adoption mutex is not poisoned");
    if self.adoption_complete.load(Ordering::Acquire) {
      return Ok(());
    }
    self.adopt_live_servers()?;
    self.adoption_complete.store(true, Ordering::Release);
    Ok(())
  }

  pub(super) fn adopt_live_servers(self: &Arc<Self>) -> anyhow::Result<()> {
    let profile_home = &self.host.profile_home;
    let server_directory =
      profile_home.join(home::OPENCODE_DIR_NAME).join(relay::SERVER_DIRECTORY_NAME);
    let sessions_directory = sessions_dir_in(profile_home);
    let opencode_backend_ids = self
      .recorded_options()
      .into_iter()
      .filter(|option| option.backend_type == "opencode")
      .map(|option| option.id)
      .collect::<HashSet<_>>();
    if !sessions_directory.exists() {
      return Ok(());
    }
    let mut live_runs = Vec::new();
    for session in fs::read_dir(&sessions_directory)? {
      let session = session?;
      let runs_directory = charliebot_store::layout::runs_dir(&session.path());
      if !runs_directory.is_dir() {
        continue;
      }
      for run in fs::read_dir(runs_directory)? {
        let run = run?;
        let metadata_path = run.path().join(charliebot_store::run_records::RUN_METADATA_NAME);
        if !metadata_path.is_file() {
          continue;
        }
        let record = read_run_record_file(&metadata_path).map_err(|error| match error {
          MetadataReadError::Io(error) => {
            anyhow::Error::new(error).context(format!("reading {}", metadata_path.display()))
          }
          MetadataReadError::Json(message) => {
            anyhow::Error::msg(message).context(format!("decoding {}", metadata_path.display()))
          }
        })?;
        if record.ended_at.is_some()
          || !record.backend.as_ref().is_some_and(|backend| opencode_backend_ids.contains(backend))
          || !record
            .pid
            .zip(record.pid_start.as_deref())
            .is_some_and(|(pid, start)| is_same_process(pid, start))
        {
          continue;
        }
        live_runs.push((record, run.path()));
      }
    }

    let mut groups: HashMap<String, AdoptionGroup> = HashMap::new();
    for (run, run_directory) in live_runs {
      let Some(turn) = relay::read_turn_record(&run_directory)? else {
        if let Some(pid) = run.pid {
          kill_owned_process_group(pid, profile_home, Signal::SIGTERM);
        }
        continue;
      };
      relay::validate_server_record_name(&turn.server_record)?;
      let record_path = server_directory.join(&turn.server_record);
      let record = relay::read_server_record(&record_path).map_err(|error| match error {
        ServerRecordReadError::Read(error) => anyhow::Error::new(error)
          .context(format!("reading OpenCode server record {}", record_path.display())),
        ServerRecordReadError::Decode(error) => anyhow::Error::new(error)
          .context(format!("decoding OpenCode server record {}", record_path.display())),
      })?;
      if !is_same_process(record.pid, &record.pid_start) {
        continue;
      }
      groups
        .entry(turn.server_record.clone())
        .or_insert_with(|| (record, record_path, Vec::new()))
        .2
        .push((run, run_directory, turn));
    }

    let active_records = groups.keys().cloned().collect::<HashSet<_>>();
    for (record_name, (record, record_path, adopted_runs)) in groups {
      let server = Arc::new(OpenCodeServer::new(Arc::clone(self), record.proxy_url.clone()));
      server.adopt_process(record.clone(), record_path, adopted_runs)?;
      self
        .adopted
        .lock()
        .expect("opencode adopted server mutex is not poisoned")
        .insert(record_name, Arc::clone(&server));
      server.start_adopted_reader();
    }
    if server_directory.is_dir() {
      for entry in fs::read_dir(&server_directory)? {
        let entry = entry?;
        if entry.path().extension().and_then(|extension| extension.to_str()) != Some("json") {
          continue;
        }
        let record_name = entry.file_name().to_string_lossy().into_owned();
        if active_records.contains(&record_name) {
          continue;
        }
        let record = relay::read_server_record(&entry.path()).map_err(|error| match error {
          ServerRecordReadError::Read(error) => anyhow::Error::new(error),
          ServerRecordReadError::Decode(error) => anyhow::Error::new(error)
            .context(format!("decoding OpenCode server record {}", entry.path().display())),
        })?;
        if is_same_process(record.pid, &record.pid_start) {
          kill_owned_process_group(record.pid, profile_home, Signal::SIGTERM);
        }
        match fs::remove_file(entry.path()) {
          Ok(()) => {}
          Err(error) if error.kind() == ErrorKind::NotFound => {}
          Err(error) => {
            return Err(error).with_context(|| format!("removing {}", entry.path().display()));
          }
        }
      }
    }
    Ok(())
  }
}
#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn complete_lines_are_visited_once_across_chunk_boundaries() {
    let mut pending = Vec::new();
    let mut search_from = 0;
    let mut lines = Vec::new();
    pending.extend_from_slice(b"data: one\npart");
    visit_complete_lines(&mut pending, &mut search_from, |line| {
      lines.push(line.to_vec());
      Ok(())
    })
    .unwrap();
    assert_eq!(pending, b"part");

    pending.extend_from_slice(b" two\ndata: three\n");
    visit_complete_lines(&mut pending, &mut search_from, |line| {
      lines.push(line.to_vec());
      Ok(())
    })
    .unwrap();

    assert_eq!(lines, [b"data: one".to_vec(), b"part two".to_vec(), b"data: three".to_vec()]);
    assert!(pending.is_empty());
    assert_eq!(search_from, 0);
  }
}
