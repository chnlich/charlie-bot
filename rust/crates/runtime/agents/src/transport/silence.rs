//! The silence limit of an agent turn: a turn whose progress has not moved for `TURN_SILENCE_LIMIT` ends.
//!
//! This module owns that rule for every transport kind, in fresh runs and in runs reattached after a restart. Each
//! Progress is read fresh from records the run already keeps. A Devin watch keeps only the launch-time session
//! identity snapshot and, once found, the session id; it never stores a progress timestamp or timer.
//!
//! - RawLog and Serve turns: the raw output log's modification time. Each append moves it, a partial line included.
//!   Replayed history does not move it.
//! - FinalStdout turns (Devin): the latest step-boundary row of the turn's session in the session store.
//!
//! A backend whose raw log marks the model's first answer can add `TURN_NO_OUTPUT_LIMIT`: while the log holds no
//! model output at all, the turn ends that long after its start instead of `TURN_SILENCE_LIMIT` after its last
//! progress. The first answer — a prompt response, a content update or an agent request — moves the turn to the
//! long rule for good. A turn that a restarted server takes over keeps the long rule.
//!
//! Process liveness, background heartbeats and queued input are not progress. The judgment measures from the run's
//! start time, so a reattached run is charged the silence that already passed on disk.

#[cfg(any(test, feature = "test-support"))]
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::{self, Display, Formatter};
use std::fs::File;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::timefmt::unix_seconds;
use charliebot_services::acp_update::update_kind;
use charliebot_services::acp_usage::response_id;
use charliebot_services::backend::{ServeTransport, TransportKind};
use nix::sys::signal::Signal;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::identity::ProcessIdentity;
use super::kill::GroupOwner;
use crate::acp::codec::SESSION_ID;

/// The silence that ends a turn: sixty minutes without progress. The longest wait a turn takes inside its session —
/// a run on its own waiting out a rate limit's stated reset, `provider_refusal::MAX_WAIT_ALONE` plus the driver's
/// jitter — stays below it, as the compile-time check in the Devin dialect states.
pub const TURN_SILENCE_LIMIT: Duration = Duration::from_secs(60 * 60);

/// The span that ends a turn whose model has not answered at all: twenty minutes from the turn's start. A refused
/// prompt counts as model output, so a turn that then waits out a rate limit is not ended by this rule; it keeps
/// `TURN_SILENCE_LIMIT`.
pub const TURN_NO_OUTPUT_LIMIT: Duration = Duration::from_secs(20 * 60);

#[cfg(any(test, feature = "test-support"))]
static TEST_SILENCE_LIMITS: OnceLock<Mutex<HashMap<PathBuf, Duration>>> = OnceLock::new();

/// A per-run test-only silence-limit override, removed when the guard drops.
#[cfg(any(test, feature = "test-support"))]
pub struct TestSilenceLimit(PathBuf);

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestSilenceLimit {
  fn drop(&mut self) {
    TEST_SILENCE_LIMITS
      .get()
      .expect("test silence limit registry was initialized")
      .lock()
      .expect("test silence limit registry is not poisoned")
      .remove(&self.0);
  }
}

/// Set a shortened silence limit for the exact raw-log path used by one fake run.
#[cfg(any(test, feature = "test-support"))]
pub fn test_silence_limit(raw_log: &Path, limit: Duration) -> anyhow::Result<TestSilenceLimit> {
  anyhow::ensure!(!limit.is_zero(), "test silence limit must be positive");
  let mut limits = TEST_SILENCE_LIMITS
    .get_or_init(Default::default)
    .lock()
    .expect("test silence limit registry is not poisoned");
  anyhow::ensure!(
    !limits.contains_key(raw_log),
    "test silence limit already exists for {}",
    raw_log.display()
  );
  limits.insert(raw_log.to_path_buf(), limit);
  Ok(TestSilenceLimit(raw_log.to_path_buf()))
}

fn silence_limit(_raw_log: &Path) -> Duration {
  #[cfg(any(test, feature = "test-support"))]
  if let Some(limit) = TEST_SILENCE_LIMITS.get().and_then(|limits| {
    limits.lock().expect("test silence limit registry is not poisoned").get(_raw_log).copied()
  }) {
    return limit;
  }
  TURN_SILENCE_LIMIT
}

/// The error returned when supervision ends a turn or cannot read its progress source.
#[derive(Debug)]
pub struct SilentTurnError(pub String);

impl Display for SilentTurnError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl std::error::Error for SilentTurnError {}

/// How often a guarded wait judges the rule. Between judgments the guard reports the turn as alive.
const JUDGMENT_INTERVAL: Duration = Duration::from_secs(5);

/// Where a turn's progress shows up.
#[derive(Clone, Debug)]
pub enum ProgressSource {
  /// The turn's raw output log.
  RawLog(PathBuf),
  /// The step-boundary rows of this turn's session in the read-only Devin session store.
  SessionStore(DevinSession),
}

/// The read-only session-store identity and progress source for a Devin turn.
#[derive(Clone, Debug)]
pub struct DevinSession {
  database: PathBuf,
  native_session_id: Option<String>,
  new_session: Option<NewDevinSession>,
}

#[derive(Clone, Debug)]
struct NewDevinSession {
  working_directory: PathBuf,
  model: String,
  run_started_at: SystemTime,
  sessions_present_at_start: Option<HashSet<String>>,
  resolved_id: Arc<Mutex<Option<String>>>,
}

impl ProgressSource {
  /// The time of the source's latest progress, or `None` when the source holds none yet.
  pub fn last_progress(&self) -> Result<Option<SystemTime>> {
    match self {
      Self::RawLog(path) => match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(
          metadata.modified().with_context(|| format!("reading mtime of {}", path.display()))?,
        )),
        Err(error) => {
          Err(error).with_context(|| format!("reading progress of raw log {}", path.display()))
        }
      },
      Self::SessionStore(session) => session_store_progress(session),
    }
  }
}

/// Open the Devin session store read-only, or `None` when Devin has not created it yet: a fresh host or a clean
/// environment has no session before its first Devin turn. An existing store that cannot be opened is an error.
fn open_session_store(database: &Path) -> Result<Option<Connection>> {
  let exists = database
    .try_exists()
    .with_context(|| format!("checking session store {}", database.display()))?;
  if !exists {
    return Ok(None);
  }
  Connection::open_with_flags(
    database,
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
  )
  .map(Some)
  .with_context(|| format!("opening session store {} read-only", database.display()))
}

/// The latest of a session's message-node times (epoch seconds) and live-row start times (RFC 3339). A session row
/// that Devin has not created yet holds no progress, so the turn is judged from its start.
fn session_store_progress(session: &DevinSession) -> Result<Option<SystemTime>> {
  let Some(connection) = open_session_store(&session.database)? else { return Ok(None) };
  let session_id = match &session.native_session_id {
    Some(session_id) => Some(session_id.clone()),
    None => {
      let new_session =
        session.new_session.as_ref().context("Devin run has no session identity selector")?;
      let mut resolved_id =
        new_session.resolved_id.lock().expect("Devin session identity mutex is not poisoned");
      if resolved_id.is_none() {
        *resolved_id = find_new_devin_session(&connection, new_session)?;
      }
      resolved_id.clone()
    }
  };
  let Some(session_id) = session_id else { return Ok(None) };
  let found: bool = connection
    .query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)", [&session_id], |row| {
      row.get(0)
    })
    .with_context(|| format!("checking Devin session {session_id}"))?;
  if !found {
    return Ok(None);
  }
  let latest_node: Option<i64> = connection
    .query_row(
      "SELECT MAX(created_at) FROM message_nodes WHERE session_id = ?1",
      [&session_id],
      |row| row.get(0),
    )
    .with_context(|| format!("reading message nodes of session {session_id}"))?;
  let mut latest = match latest_node {
    Some(seconds) => Some(
      UNIX_EPOCH
        .checked_add(Duration::from_secs(u64::try_from(seconds).context("negative node time")?))
        .context("message-node time exceeds the system clock range")?,
    ),
    None => None,
  };
  let mut statement = connection
    .prepare("SELECT started_at FROM live_row_times WHERE session_id = ?1")
    .with_context(|| format!("preparing live row times of session {session_id}"))?;
  let rows = statement
    .query_map([&session_id], |row| row.get::<_, String>(0))
    .with_context(|| format!("reading live row times of session {session_id}"))?;
  for row in rows {
    let text = row.with_context(|| format!("reading live row time of session {session_id}"))?;
    let started = OffsetDateTime::parse(&text, &Rfc3339)
      .with_context(|| format!("parsing live row time {text}"))?;
    let time = SystemTime::from(started);
    latest = Some(latest.map_or(time, |current| current.max(time)));
  }
  Ok(latest)
}

/// Find the new Devin session created by this run. A same-directory, same-model collision is an identity error rather
/// than permission to watch another session.
fn existing_devin_sessions(
  database: &Path,
  working_directory: &Path,
  model: &str,
  run_started_at: SystemTime,
) -> Result<HashSet<String>> {
  let Some(connection) = open_session_store(database)? else { return Ok(HashSet::new()) };
  let started_seconds = unix_seconds(run_started_at);
  let mut statement = connection
    .prepare(
      "SELECT id FROM sessions WHERE working_directory = ?1 AND model = ?2 AND created_at >= ?3",
    )
    .context("preparing Devin existing-session lookup")?;
  let rows = statement
    .query_map(
      rusqlite::params![working_directory.to_string_lossy(), model, started_seconds],
      |row| row.get::<_, String>(0),
    )
    .context("querying Devin existing sessions")?;
  rows.map(|row| row.context("reading Devin existing-session id")).collect()
}

fn new_devin_session(
  database: &Path,
  working_directory: &Path,
  model: &str,
  run_started_at: SystemTime,
  snapshot_existing: bool,
) -> Result<NewDevinSession> {
  let sessions_present_at_start = snapshot_existing
    .then(|| existing_devin_sessions(database, working_directory, model, run_started_at))
    .transpose()?;
  Ok(NewDevinSession {
    sessions_present_at_start,
    working_directory: working_directory.to_path_buf(),
    model: model.to_string(),
    run_started_at,
    resolved_id: Arc::new(Mutex::new(None)),
  })
}

/// The turn that [`turn_watch`] watches.
pub struct TurnWatchSpec<'a> {
  pub transport: TransportKind,
  pub raw_log: &'a Path,
  pub store: Option<PathBuf>,
  pub native_session_id: Option<&'a str>,
  pub working_directory: &'a Path,
  pub model: Option<&'a str>,
  pub started_at: SystemTime,
  /// Exclude the matching sessions that exist now from the new-session lookup: true at launch. A run reattached after
  /// restart passes false, since no launch-time snapshot survives, and matches sessions created since `started_at`.
  pub snapshot_existing: bool,
}

fn find_new_devin_session(
  connection: &Connection,
  new_session: &NewDevinSession,
) -> Result<Option<String>> {
  let started_seconds = unix_seconds(new_session.run_started_at);
  let mut statement = connection
    .prepare(
      "SELECT id FROM sessions WHERE working_directory = ?1 AND model = ?2 AND created_at >= ?3 \
       ORDER BY created_at",
    )
    .context("preparing Devin new-session lookup")?;
  let rows = statement
    .query_map(
      rusqlite::params![
        new_session.working_directory.to_string_lossy(),
        new_session.model,
        started_seconds
      ],
      |row| row.get::<_, String>(0),
    )
    .context("querying Devin new sessions")?;
  let mut candidates = Vec::with_capacity(2);
  for row in rows {
    let session_id = row.context("reading Devin new-session candidate")?;
    if !new_session.sessions_present_at_start.as_ref().is_some_and(|ids| ids.contains(&session_id))
    {
      candidates.push(session_id);
      if candidates.len() == 2 {
        break;
      }
    }
  }
  match candidates.as_slice() {
    [] => Ok(None),
    [session_id] => Ok(Some(session_id.clone())),
    [first, second] => anyhow::bail!(
      "Devin run session identity is ambiguous: sessions {first} and {second} match {} and model {}",
      new_session.working_directory.display(),
      new_session.model
    ),
    _ => unreachable!("the Devin session query returns at most two candidates"),
  }
}

/// The silence rule of a turn of `spec.transport`. A RawLog or Serve turn is watched on its raw log. A FinalStdout turn
/// is watched on its session rows in `spec.store`, using its native id or, for a new session, its unique
/// directory/model/start match until the store creates the session row.
pub fn turn_watch(spec: TurnWatchSpec<'_>) -> Result<Option<Arc<SilenceWatch>>> {
  let TurnWatchSpec {
    transport,
    raw_log,
    store,
    native_session_id,
    working_directory,
    model,
    started_at,
    snapshot_existing,
  } = spec;
  let source = match transport {
    TransportKind::RawLog | TransportKind::Serve => {
      return Ok(Some(raw_log_watch(raw_log, started_at)));
    }
    TransportKind::FinalStdout => {
      let database = store.context("FinalStdout transport has no session store")?;
      let new_session = native_session_id
        .is_none()
        .then(|| {
          let model =
            model.context("FinalStdout run has no native id or model for new-session lookup")?;
          new_devin_session(&database, working_directory, model, started_at, snapshot_existing)
        })
        .transpose()?;
      ProgressSource::SessionStore(DevinSession {
        database,
        native_session_id: native_session_id.map(str::to_string),
        new_session,
      })
    }
  };
  Ok(Some(Arc::new(SilenceWatch::new(source, started_at, silence_limit(raw_log)))))
}

/// The silence rule of a RawLog or Serve turn.
pub fn raw_log_watch(raw_log: &Path, started_at: SystemTime) -> Arc<SilenceWatch> {
  Arc::new(SilenceWatch::new(
    ProgressSource::RawLog(raw_log.to_path_buf()),
    started_at,
    silence_limit(raw_log),
  ))
}

/// The silence rule of an ACP turn: `no_output_limit` from the turn's start while its raw log shows no model output,
/// the ordinary silence limit once the model has answered.
pub fn acp_raw_log_watch(
  raw_log: &Path,
  started_at: SystemTime,
  no_output_limit: Duration,
) -> Arc<SilenceWatch> {
  Arc::new(SilenceWatch::new_with_no_output(
    ProgressSource::RawLog(raw_log.to_path_buf()),
    started_at,
    silence_limit(raw_log),
    no_output_limit,
    raw_log,
  ))
}

/// End a silent turn through its transport and its private process group. A process that exited or changed identity
/// before SIGTERM wins the race and is left alone.
pub async fn terminate_silent_turn(
  identity: &ProcessIdentity,
  owner: GroupOwner<'_>,
  mut is_alive: impl FnMut() -> bool,
  serve: Option<&dyn ServeTransport>,
) -> Result<bool> {
  if !is_alive() {
    return Ok(false);
  }
  if identity.pid_start.is_none() {
    anyhow::bail!("cannot end a silent turn without its pinned process start identity");
  }
  if !super::kill::process_group_matches_identity(identity)? {
    return Ok(false);
  }
  if let Some(serve) = serve
    && let Err(error) = serve.finish_active_turn(identity.pid).await
  {
    tracing::error!(
      target: AGENTS_LOG_TARGET,
      pid = identity.pid,
      error = %error,
      "silent_serve_turn_finish_failed"
    );
  }
  if !is_alive() {
    return Ok(serve.is_some());
  }
  if !super::kill::kill_group_for_owner(identity, owner, Signal::SIGTERM)? {
    return Ok(false);
  }
  let deadline = tokio::time::Instant::now() + super::kill::KILL_ESCALATION_GRACE;
  while is_alive() && tokio::time::Instant::now() < deadline {
    tokio::time::sleep(super::kill::KILL_ESCALATION_POLL).await;
  }
  if is_alive() {
    super::kill::kill_group_for_owner(identity, owner, Signal::SIGKILL)?;
  }
  Ok(true)
}

/// Preserve the silence-limit failure when its verified termination path itself fails.
pub async fn terminate_confirmed_silent_turn(
  message: &str,
  identity: &ProcessIdentity,
  owner: GroupOwner<'_>,
  is_alive: impl FnMut() -> bool,
  serve: Option<&dyn ServeTransport>,
) -> Result<bool> {
  terminate_silent_turn(identity, owner, is_alive, serve).await.map_err(|error| {
    anyhow::Error::new(SilentTurnError(format!("{message}; termination failed: {error:#}")))
  })
}

/// Supervise a Serve turn while it follows its raw log, then end only that turn and its private relay when silent.
pub async fn supervise_serve_turn<F, T>(
  future: F,
  watch: Arc<SilenceWatch>,
  identity: ProcessIdentity,
  owner: GroupOwner<'_>,
  serve: Arc<dyn ServeTransport>,
  is_alive: impl Fn() -> bool,
  cancelled: impl Fn() -> bool,
) -> Result<(T, Option<String>)>
where
  F: Future<Output = T>,
{
  tokio::pin!(future);
  let mut result = None;
  let mut silence_message = None;
  let mut next_judgment = tokio::time::Instant::now();
  loop {
    tokio::select! {
      biased;
      value = &mut future => {
        result = Some(value);
        break;
      }
      _ = tokio::time::sleep_until(next_judgment) => {}
    }
    if !cancelled()
      && !watch.keeps_running(is_alive())
      && let Some(message) = watch.confirm_end()
    {
      tokio::select! {
        biased;
        value = &mut future => {
          result = Some(value);
          break;
        }
        _ = std::future::ready(()) => {}
      }
      if terminate_confirmed_silent_turn(
        &message,
        &identity,
        owner,
        || is_alive() && !cancelled(),
        Some(serve.as_ref()),
      )
      .await?
      {
        silence_message = Some(message);
        break;
      }
    }
    next_judgment = tokio::time::Instant::now() + JUDGMENT_INTERVAL;
  }
  let result = match result {
    Some(result) => result,
    None => future.await,
  };
  Ok((result, silence_message))
}

/// The liveness that a wait on a turn uses: `is_alive`, narrowed by the silence rule when the turn has a `watch`. Once
/// the rule ends the turn, the liveness is false and the watch's `end` holds the message.
pub fn judged_alive(
  watch: Option<Arc<SilenceWatch>>,
  is_alive: impl Fn() -> bool,
) -> impl Fn() -> bool {
  move || {
    let alive = is_alive();
    watch.as_ref().map_or(alive, |watch| watch.keeps_running(alive))
  }
}

/// The end of one turn by the silence rule. The first judgment that ends the turn sets it once; later judgments keep
/// the first message.
#[derive(Clone, Default)]
pub struct SilenceEnd(Arc<Mutex<Option<String>>>);

impl SilenceEnd {
  /// The message that ended the turn, once the rule has ended it.
  pub fn message(&self) -> Option<String> {
    self.0.lock().expect("silence end mutex is not poisoned").clone()
  }

  fn set(&self, message: String) {
    *self.0.lock().expect("silence end mutex is not poisoned") = Some(message);
  }

  fn clear(&self) {
    *self.0.lock().expect("silence end mutex is not poisoned") = None;
  }
}

/// The `session/update` kinds that carry no model output: session state the handshake and the agent's own notices
/// report. Every other kind — the chunks, the tool calls, the plan, the usage rows and any kind a newer agent adds —
/// counts as the model at work, so an unrecognized kind keeps the long rule rather than ending a working turn.
const NON_OUTPUT_UPDATES: &[&str] = &[
  "config_option_update",
  "current_mode_update",
  "session_info_update",
  "available_commands_update",
  "user_message_chunk",
];

/// Whether one raw-log line proves the model answered: a response to a prompt request (a refusal included), a
/// `session/update` of a kind that is not session state, or a request the agent makes of the client. Handshake
/// answers, agent notices and session state do not.
fn acp_model_output(line: &[u8]) -> bool {
  let Ok(raw) = serde_json::from_slice::<Value>(line) else { return false };
  if response_id(&raw).is_some() {
    return true;
  }
  let Some(method) = raw.get("method").and_then(Value::as_str) else { return false };
  if method == "session/update" {
    return match raw.pointer("/params/update").and_then(update_kind) {
      Some(kind) => !NON_OUTPUT_UPDATES.contains(&kind),
      None => true,
    };
  }
  raw.get("id").is_some()
}

/// Whether one raw-log line answers the session request. The history that `session/load` replays comes before that
/// answer, so nothing up to it is this turn's output.
fn answers_session_request(line: &[u8]) -> bool {
  serde_json::from_slice::<Value>(line).is_ok_and(|raw| {
    raw.get("id").and_then(Value::as_u64) == Some(SESSION_ID) && raw.get("method").is_none()
  })
}

/// Whether a raw log holds a line that proves the model answered. Only bytes appended since the last scan are read,
/// so a judgment costs the size of the newest output; the first answer latches for the watch's life.
struct ModelOutputProbe {
  path: PathBuf,
  offset: Mutex<u64>,
  session_answered: AtomicBool,
  seen: AtomicBool,
}

impl ModelOutputProbe {
  fn new(path: PathBuf) -> Self {
    Self {
      path,
      offset: Mutex::new(0),
      session_answered: AtomicBool::new(false),
      seen: AtomicBool::new(false),
    }
  }

  /// Whether the log holds a model-output line. A trailing partial line waits for its newline.
  fn seen(&self) -> Result<bool> {
    if self.seen.load(Ordering::Acquire) {
      return Ok(true);
    }
    let mut file = File::open(&self.path)
      .with_context(|| format!("reading the agent output {}", self.path.display()))?;
    let offset = *self.offset.lock().expect("model output probe mutex is not poisoned");
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file
      .read_to_end(&mut bytes)
      .with_context(|| format!("reading the agent output {}", self.path.display()))?;
    let complete = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
    for line in bytes[..complete].split(|byte| *byte == b'\n') {
      if !self.session_answered.load(Ordering::Acquire) {
        self.session_answered.store(answers_session_request(line), Ordering::Release);
      } else if acp_model_output(line) {
        self.seen.store(true, Ordering::Release);
      }
    }
    *self.offset.lock().expect("model output probe mutex is not poisoned") =
      offset + complete as u64;
    Ok(self.seen.load(Ordering::Acquire))
  }
}

/// The shorter rule of a turn whose model has not answered: `limit` from the turn's start while `probe`'s raw log
/// shows no model output.
struct NoOutputRule {
  limit: Duration,
  probe: ModelOutputProbe,
}

/// The silence rule of one turn, judged against its progress source.
pub struct SilenceWatch {
  source: ProgressSource,
  started_at: SystemTime,
  limit: Duration,
  no_output: Option<NoOutputRule>,
  end: SilenceEnd,
  last_judged: Mutex<Option<Instant>>,
}

impl SilenceWatch {
  /// The rule for a turn started at `started_at` whose progress is read from `source`.
  pub fn new(source: ProgressSource, started_at: SystemTime, limit: Duration) -> Self {
    Self {
      source,
      started_at,
      limit,
      no_output: None,
      end: SilenceEnd::default(),
      last_judged: Mutex::new(None),
    }
  }

  /// The rule of a turn whose raw log marks model output: `no_output_limit` from `started_at` while `raw_log` holds
  /// no answer, `limit` of silence once it does.
  pub fn new_with_no_output(
    source: ProgressSource,
    started_at: SystemTime,
    limit: Duration,
    no_output_limit: Duration,
    raw_log: &Path,
  ) -> Self {
    Self {
      no_output: Some(NoOutputRule {
        limit: no_output_limit,
        probe: ModelOutputProbe::new(raw_log.to_path_buf()),
      }),
      ..Self::new(source, started_at, limit)
    }
  }

  /// The ending that this rule has set for the turn, if any.
  pub fn end(&self) -> SilenceEnd {
    self.end.clone()
  }

  /// Re-read progress immediately before a caller finalizes an ended turn. New progress clears the pending end so its
  /// wait can continue; a source error remains an explicit failure.
  pub fn confirm_end(&self) -> Option<String> {
    let previous = self.end.message()?;
    if previous.starts_with("silence check failed:") {
      return Some(previous);
    }
    match self.limit_message(SystemTime::now) {
      Ok(Some(message)) => {
        self.end.set(message.clone());
        Some(message)
      }
      Ok(None) => {
        self.end.clear();
        None
      }
      Err(error) => {
        let message = format!("silence check failed: {error:#}");
        tracing::error!(target: AGENTS_LOG_TARGET, error = %format!("{error:#}"), "turn_silence_check_failed");
        self.end.set(message.clone());
        Some(message)
      }
    }
  }

  /// Whether a wait keeps the turn running, given whether its process `is_alive`. The rule is judged at most once per
  /// `JUDGMENT_INTERVAL`, and only for a live process. Once it ends the turn, this is false and `end` holds the
  /// message.
  pub fn keeps_running(&self, is_alive: bool) -> bool {
    if !is_alive {
      return false;
    }
    if self.end.message().is_some() && self.confirm_end().is_some() {
      return false;
    }
    {
      let mut last = self.last_judged.lock().expect("silence judgment mutex is not poisoned");
      if last.is_some_and(|at| at.elapsed() < JUDGMENT_INTERVAL.min(self.limit)) {
        return true;
      }
      *last = Some(Instant::now());
    }
    self.judge_now(true)
  }

  /// Judge immediately without the polling interval, for the final check before a turn completes.
  pub fn judge_now(&self, is_alive: bool) -> bool {
    if !is_alive || self.end.message().is_some() {
      return false;
    }
    match self.limit_message(SystemTime::now) {
      Ok(Some(_)) => match self.limit_message(SystemTime::now) {
        Ok(Some(message)) => {
          tracing::warn!(target: AGENTS_LOG_TARGET, message = %message, "turn_silence_limit_reached");
          self.end.set(message);
        }
        Ok(None) => {}
        Err(error) => self.set_read_error(error),
      },
      Ok(None) => {}
      Err(error) => self.set_read_error(error),
    }
    self.end.message().is_none()
  }

  fn set_read_error(&self, error: anyhow::Error) {
    tracing::error!(target: AGENTS_LOG_TARGET, error = format!("{error:#}"), "turn_silence_check_failed");
    self.end.set(format!("silence check failed: {error:#}"));
  }

  /// The ending message for a turn that is silent at `now`, or `None` while it is within the limit. A failed read
  /// ends the turn with the read's error, because the rule then cannot tell whether the turn is making progress.
  #[cfg(test)]
  fn judge(&self, now: SystemTime) -> Option<String> {
    match self.limit_message(|| now) {
      Ok(message) => message,
      Err(error) => {
        tracing::error!(target: AGENTS_LOG_TARGET, error = format!("{error:#}"), "turn_silence_check_failed");
        Some(format!("silence check failed: {error:#}"))
      }
    }
  }

  /// The ending message for a turn that is silent when `clock` is read, or `None` while it is within the limit. The
  /// progress is read before the clock, so a progress write that lands during the judgment is never later than the
  /// clock reading it is judged against. A failed read ends the turn with the read's error, because the rule then
  /// cannot tell whether the turn is making progress.
  fn limit_message(&self, clock: impl FnOnce() -> SystemTime) -> Result<Option<String>> {
    let model_answered = self.no_output.as_ref().map_or(Ok(true), |rule| rule.probe.seen())?;
    let last =
      self.source.last_progress()?.map_or(self.started_at, |time| time.max(self.started_at));
    let now = clock();
    if let Some(rule) = &self.no_output
      && !model_answered
    {
      let waited =
        now.duration_since(self.started_at).context("system clock precedes the turn start")?;
      if waited >= rule.limit {
        return Ok(Some(format!(
          "agent turn ended at the no-output limit: the model never answered for {} s",
          waited.as_secs()
        )));
      }
    }
    let silent =
      now.duration_since(last).context("system clock precedes the last progress time")?;
    if silent < self.limit {
      return Ok(None);
    }
    let last_text =
      OffsetDateTime::from(last).format(&Rfc3339).context("formatting last progress time")?;
    Ok(Some(format!(
      "agent turn ended at the silence limit: no progress for {} s; last progress at {last_text}",
      self.limit.as_secs()
    )))
  }
}

#[cfg(test)]
mod tests;
