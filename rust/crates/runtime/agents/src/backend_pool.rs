//! Process-local backend rotation for unpinned work. Each call selects a slot through the shared quota ledger.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::fmt::{Display, Formatter};
use std::io::ErrorKind;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use charliebot_core::config::{CallTarget, CharlieBotConfig};
use charliebot_core::event_types::API_ERROR_STATUS;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::slot::Slot;
use charliebot_core::text_repr;
use charliebot_core::timeouts::ROUTER_TIMEOUT_SECONDS;
use charliebot_services::{HookError, RuntimeHooks};
use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use time::{OffsetDateTime, UtcOffset};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use crate::policy_refusal;
use crate::quota_ledger::{CooldownReason, LedgerEntry, QuotaLedger};
use crate::slot_reservation::ReservationTable;
use crate::slot_selector::{Choice, RotationPositions, SelectionContext, SlotSelector};
use crate::temporary_unavailable::is_temporary_unavailable_error;
use charliebot_store::metadata::UtcDateTime;

/// Error substrings that mark a backend as out of quota. The aigw gateway's `402 Insufficient Balance` text is one.
pub const QUOTA_ERROR_PATTERNS: &[&str] = &[
  "quota exhausted",
  "quota exceeded",
  "insufficient quota",
  "over quota",
  "rate limit exceeded",
  "rate limit reached",
  "rate limit rejected",
  "rate-limit exceeded",
  "rate-limit reached",
  "rate-limit rejected",
  "rate_limited",
  "rate_limit_error",
  "rate limited",
  "too many requests",
  "resource_exhausted",
  "429",
  "out of token",
  "out-of-token",
  "insufficient tokens",
  "insufficient balance",
  "tokens exhausted",
  "quota",
  "rate limit",
  "usage limit",
  "budget has been exceeded",
];

/// Error substrings that mark a member refusing access: Claude Code's authentication-failure marker and the
/// gateway's model-access refusal.
pub const ACCESS_REFUSED_PATTERNS: &[&str] =
  &["failed to authenticate", "not allowed to access model"];

pub use charliebot_services::backend::MemberFailure;

/// The session metadata slot that records the route a delegation keeps.
pub const METADATA_OWNER: &str = "backend_pool";

/// The route a request keeps on its session: the backend ids the router named, and the router's explanation.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct BackendRoute {
  pub backends: Vec<String>,
  pub reason: String,
}

/// Field names of the stdin JSON request `backends.routing.command` receives and the stdout JSON answer it returns.
/// `charliebot router` reads and writes the same contract through these names and [`RouterAnswer`].
pub const ROUTER_ROLE_FIELD: &str = "role";
pub const ROUTER_TEXT_FIELD: &str = "text";
pub const ROUTER_CANDIDATES_FIELD: &str = "candidates";
pub const ROUTER_CANDIDATE_ID_FIELD: &str = "id";
pub const ROUTER_CANDIDATE_COOLING_UNTIL_FIELD: &str = "cooling_until";
pub const ROUTER_SESSION_BACKEND_FIELD: &str = "session_backend";
pub const ROUTER_ROUTED_FIELD: &str = "routed";
/// The backend ids key in the router's answer. A session's `route` record ([`BackendRoute`]) stores the same key, so
/// its readers use this constant.
pub const ROUTER_BACKENDS_FIELD: &str = "backends";
pub const ROUTER_REASON_FIELD: &str = "reason";

/// One router answer: whether the router routed the request, the backend ids in preference order, and the reason.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RouterAnswer {
  pub routed: bool,
  pub backends: Vec<String>,
  pub reason: String,
}

/// Where one routed request runs.
#[derive(Debug)]
pub enum RouteTarget {
  /// The router did not route the request, or the router failed: the caller's default path runs it.
  NotRouted,
  /// The id the router named, with a selectable member. The delegation selects the member this id resolves to.
  Backend(String),
  /// The id the router named, with no selectable member. A delegation refuses it, naming each member and its recovery
  /// time; a thread session takes its unrouted backend.
  Cooling(String),
}

/// One routed request: the route its session keeps, and where it runs.
#[derive(Debug)]
pub struct RoutedRequest {
  pub route: BackendRoute,
  pub target: RouteTarget,
}

impl RoutedRequest {
  /// The request after a router failure: it takes the caller's default path, and its route names the failure.
  pub fn failed(error: &RouterError) -> Self {
    Self {
      route: BackendRoute { backends: Vec::new(), reason: format!("router failed: {error}") },
      target: RouteTarget::NotRouted,
    }
  }
}

/// A configured router could not start or did not answer its contract.
#[derive(Debug)]
pub struct RouterError(String);

impl Display for RouterError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl std::error::Error for RouterError {}

/// The state every unpinned backend caller shares: the quota ledger, the reservations of the runs in flight, the rotation
/// positions of the rotate pools, and the registry whose account providers expand each option into its slots.
pub struct BackendPool {
  registry: Arc<RuntimeHooks>,
  ledger: Arc<QuotaLedger>,
  reservations: Arc<ReservationTable>,
  positions: Arc<RotationPositions>,
}

impl BackendPool {
  /// Build the pool on top of the owners that the startup step or the CLI host creates.
  pub fn new(
    registry: Arc<RuntimeHooks>,
    ledger: Arc<QuotaLedger>,
    reservations: Arc<ReservationTable>,
    positions: Arc<RotationPositions>,
  ) -> Self {
    Self { registry, ledger, reservations, positions }
  }

  /// The quota ledger every caller reads cooldowns from and records failures into.
  pub fn ledger(&self) -> Arc<QuotaLedger> {
    Arc::clone(&self.ledger)
  }

  /// The reservation table the runs in flight hold their headroom in.
  pub fn reservations(&self) -> Arc<ReservationTable> {
    Arc::clone(&self.reservations)
  }

  /// The registry whose account providers this pool's options are expanded through.
  pub fn registry(&self) -> Arc<RuntimeHooks> {
    Arc::clone(&self.registry)
  }

  /// One selector over the process-wide owners this pool holds.
  pub fn selector<'a>(&'a self, cfg: &'a CharlieBotConfig) -> SlotSelector<'a> {
    SlotSelector::new(
      cfg,
      Arc::clone(&self.registry),
      Arc::clone(&self.ledger),
      Arc::clone(&self.reservations),
      Arc::clone(&self.positions),
    )
  }

  /// Record a failure of `backend_id` as a whole option. An account-backed option and a local selection refusal produce
  /// no row; reasons that the ledger cannot record are errors.
  pub fn record_member_failure(
    &self,
    cfg: &CharlieBotConfig,
    backend_id: &str,
    reason: &str,
    detail: &str,
    resets_at: Option<UtcDateTime>,
  ) -> anyhow::Result<Option<LedgerEntry>> {
    let reason = CooldownReason::from_event_reason(reason)
      .ok_or_else(|| anyhow::anyhow!("failure reason '{reason}' names no cooldown reason"))?;
    let failed = Slot { option_id: backend_id.to_string(), account_label: None };
    self.selector(cfg).record_failure(&failed, None, reason, detail, resets_at, UtcDateTime::now())
  }

  /// Ask `backends.routing.command` for one request's answer. `session_backend` is the delegating session's backend id,
  /// or None for a thread.
  pub async fn route(
    &self,
    cfg: &CharlieBotConfig,
    role: &str,
    text: &str,
    candidates: &[String],
    session_backend: Option<&str>,
  ) -> Result<RouterAnswer, RouterError> {
    let routing = cfg
      .backends
      .routing
      .as_ref()
      .ok_or_else(|| RouterError("backends.routing is not configured".to_string()))?;
    let payload = json!({
      (ROUTER_ROLE_FIELD): role,
      (ROUTER_TEXT_FIELD): text,
      (ROUTER_CANDIDATES_FIELD): self.route_candidates(cfg, candidates)?,
      (ROUTER_SESSION_BACKEND_FIELD): session_backend,
    });
    self
      .route_command(
        &routing.command,
        payload,
        candidates,
        StdDuration::from_secs(ROUTER_TIMEOUT_SECONDS),
      )
      .await
  }

  /// Turn one router answer into the route the request keeps and the place it runs. A routed answer names exactly one
  /// id, which the delegation resolves. An id with no selectable member is `Cooling`.
  pub fn decide(
    &self,
    cfg: &CharlieBotConfig,
    caller: &str,
    answer: RouterAnswer,
  ) -> anyhow::Result<RoutedRequest> {
    let RouterAnswer { routed, backends, reason } = answer;
    if !routed {
      return Ok(RoutedRequest {
        route: BackendRoute { backends, reason },
        target: RouteTarget::NotRouted,
      });
    }
    let [backend] = backends.as_slice() else {
      anyhow::bail!(
        "{caller}: a routed answer names exactly one backend id, got {}",
        backends.len()
      );
    };
    let backend = backend.clone();
    if self
      .selector(cfg)
      .peek(&backend, &SelectionContext::new(UtcDateTime::now()))?
      .choice
      .is_some()
    {
      return Ok(RoutedRequest {
        route: BackendRoute { backends, reason },
        target: RouteTarget::Backend(backend),
      });
    }
    let reason = format!("{reason}; {backend} cooling; ran on the default path");
    Ok(RoutedRequest {
      route: BackendRoute { backends, reason },
      target: RouteTarget::Cooling(backend),
    })
  }

  /// Run the router command on `payload` and parse its answer against the candidate ids it was offered.
  async fn route_command(
    &self,
    command: &[String],
    payload: Value,
    candidates: &[String],
    timeout: StdDuration,
  ) -> Result<RouterAnswer, RouterError> {
    let program = command
      .first()
      .ok_or_else(|| RouterError("backends.routing.command is empty".to_string()))?;
    let input = serde_json::to_vec(&payload)
      .map_err(|error| RouterError(format!("could not encode router input: {error}")))?;
    let mut process = Command::new(program);
    process
      .args(&command[1..])
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .process_group(0)
      .kill_on_drop(true);
    let mut child = process.spawn().map_err(|error| {
      RouterError(format!("backend router command {program} could not start: {error}"))
    })?;
    let pid = child.id().expect("a spawned router has a process id");
    let _group_guard = RouterProcessGroupGuard { pid };
    let output = match tokio::time::timeout(timeout, communicate(&mut child, &input)).await {
      Ok(Ok(output)) => output,
      Ok(Err(error)) => {
        return Err(RouterError(format!(
          "backend router command {program} communication failed: {error}"
        )));
      }
      Err(_) => {
        kill_router_group(pid).map_err(|error| {
          RouterError(format!("could not stop backend router command {program}: {error}"))
        })?;
        child.wait().await.map_err(|error| {
          RouterError(format!("could not reap timed out backend router command {program}: {error}"))
        })?;
        return Err(RouterError(format!(
          "backend router command {program} timed out after {}s",
          timeout.as_secs()
        )));
      }
    };
    kill_router_group(pid).map_err(|error| {
      RouterError(format!("could not clean up backend router command {program}: {error}"))
    })?;
    parse_router_output(program, output, candidates)
  }

  /// The candidate entries the router reads. A candidate names the moment it becomes selectable again, and no moment while
  /// one of its slots is selectable.
  fn route_candidates(
    &self,
    cfg: &CharlieBotConfig,
    candidates: &[String],
  ) -> Result<Vec<Value>, RouterError> {
    let now = UtcDateTime::now();
    let selector = self.selector(cfg);
    candidates
      .iter()
      .map(|candidate| {
        let cooling_until = selector
          .cooling_until(candidate, &SelectionContext::new(now))
          .map_err(|error| RouterError(format!("could not read the cooling of {candidate}: {error:#}")))?
          .map(|until| format_isoformat(until.into_inner()));
        Ok(json!({(ROUTER_CANDIDATE_ID_FIELD): candidate, (ROUTER_CANDIDATE_COOLING_UNTIL_FIELD): cooling_until}))
      })
      .collect()
  }
}

/// The slots one call of a `backends.calls` class tries, in selector order. Each selected slot is excluded on the next
/// pass, so a caller that records a failed slot out moves to the next one. An unset class yields nothing. The caller
/// decides what an unset class means.
pub fn one_shot_members<'a>(
  cfg: &'a CharlieBotConfig,
  pool: Arc<BackendPool>,
  caller: &'a str,
  target: Option<&'a CallTarget>,
) -> impl Iterator<Item = anyhow::Result<Choice>> + 'a {
  let mut tried: Vec<Slot> = Vec::new();
  let mut done = false;
  std::iter::from_fn(move || {
    if done {
      return None;
    }
    let next = (|| -> anyhow::Result<Option<Choice>> {
      match target {
        None => Ok(None),
        Some(CallTarget::Session) => {
          Err(anyhow::anyhow!("backends.calls.{caller} cannot name the session"))
        }
        Some(CallTarget::Backend(id)) => {
          let selector = pool.selector(cfg);
          let now = UtcDateTime::now();
          let mut ctx = SelectionContext::new(now);
          ctx.excluded_slots.clone_from(&tried);
          match selector.select(id, &ctx)?.choice {
            Some(choice) => Ok(Some(choice)),
            None if tried.is_empty() => {
              Err(anyhow::anyhow!(selector.exhausted_message(id, &SelectionContext::new(now))?))
            }
            None => Ok(None),
          }
        }
      }
    })();
    match next {
      Ok(Some(choice)) => {
        tried.push(choice.slot.clone());
        Some(Ok(choice))
      }
      Ok(None) => {
        done = true;
        None
      }
      Err(error) => {
        done = true;
        Some(Err(error))
      }
    }
  })
}

/// Return whether an error string contains a known quota error substring. A bare status code matches only as a whole
/// token: a request id carries the same digits, and a request error that names one must fail fast.
pub fn is_quota_error(text: &str) -> bool {
  let lowered = text.to_lowercase();
  QUOTA_ERROR_PATTERNS.iter().any(|pattern| {
    if pattern.bytes().all(|byte| byte.is_ascii_digit()) {
      contains_token(&lowered, pattern)
    } else {
      lowered.contains(pattern)
    }
  })
}

/// Whether `token` occurs in `text` with no letter, digit or underscore on either side.
fn contains_token(text: &str, token: &str) -> bool {
  let is_word = |character: char| character.is_alphanumeric() || character == '_';
  text.match_indices(token).any(|(start, _)| {
    !text[..start].chars().next_back().is_some_and(is_word)
      && !text[start + token.len()..].chars().next().is_some_and(is_word)
  })
}

/// Return whether an error text marks a spent quota rather than a temporary failure. This is the one verdict that
/// manager turns and worker runs share: a quota substring matches and no temporary-failure substring does.
pub fn is_spent_quota_error(text: &str) -> bool {
  is_quota_error(text) && !is_temporary_unavailable_error(text)
}

/// Sort one member failure from a launch verdict and its text. A stated quota verdict decides first. A spent
/// quota text comes next. A model route's policy refusal follows, so its authentication-shaped line does not sort as a
/// login failure. A refusal of authentication or model access comes after it. Anything else is other. Every record
/// site uses this one sort. A text that matches both a quota error and an access refusal is a quota failure, because
/// the quota check runs first.
pub fn classify_member_failure(text: &str, quota_exhausted: Option<bool>) -> MemberFailure {
  if quota_exhausted == Some(true) || is_spent_quota_error(text) {
    MemberFailure::Quota
  } else if policy_refusal::is_policy_refusal_error(text) {
    MemberFailure::PolicyRefused
  } else if is_access_refused_error(text) {
    MemberFailure::AccessRefused
  } else {
    MemberFailure::Other
  }
}

/// Return whether an error text marks an authentication or model-access refusal. A `401` or `403` counts only as the
/// status an `API Error` line states, so `400 Bad Request` and a request id that carries the same digits never match.
pub fn is_access_refused_error(text: &str) -> bool {
  let lowered = text.to_lowercase();
  ACCESS_REFUSED_PATTERNS.iter().any(|pattern| lowered.contains(pattern))
    || lowered.lines().any(|line| matches!(api_error_status(line), Some("401" | "403")))
}

/// The status code that the first `API Error` on a line states: the first alphanumeric run after the marker.
fn api_error_status(line: &str) -> Option<&str> {
  let after = line.split_once("api error")?.1;
  let status = after.trim_start_matches(|character: char| !character.is_alphanumeric());
  status.split(|character: char| !character.is_alphanumeric()).next()
}

/// Return whether a Claude Code `result` event reports a temporary backend failure. A present status decides alone:
/// 429 and 5xx fail over, and any other integer or non-integer status does not, without reading the text. A null or
/// absent status falls back to the text of the result.
pub fn is_temporary_unavailable_result(event: &Value) -> bool {
  match event.get(API_ERROR_STATUS) {
    None | Some(Value::Null) => is_temporary_unavailable_error(
      &event.get("result").map(text_repr::value_str).unwrap_or_default(),
    ),
    Some(status) => status.as_i64().is_some_and(|code| code == 429 || code >= 500),
  }
}

/// Register the session metadata slot the backend pool owns: the `route` each session carries.
pub const PACKAGE: &str = "features.backend_pool";

pub fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.metadata_slot_with_validator(
    MetadataSlot {
      owner: METADATA_OWNER,
      on: MetadataFile::Session,
      after: None,
      fields: vec![SlotField { name: "route", default: Value::Null }],
    },
    validate_backend_pool_fields,
  )
}

/// The process-wide pool: the quota ledger under `home`, the reservation table, the rotation positions, and the pool over
/// them. The ledger reads its file on first use, so building the pool does not touch the disk.
pub fn build_pool(
  home: &Path,
  hooks: Arc<RuntimeHooks>,
  reservations_enabled: bool,
) -> Arc<BackendPool> {
  Arc::new(BackendPool::new(
    hooks,
    Arc::new(QuotaLedger::open(home)),
    Arc::new(ReservationTable::new(reservations_enabled)),
    Arc::new(RotationPositions::default()),
  ))
}

fn validate_backend_pool_fields(values: &mut Map<String, Value>) -> Option<String> {
  if let Some(route) = values.get("route")
    && !route.is_null()
    && serde_json::from_value::<BackendRoute>(route.clone()).is_err()
  {
    return Some("route must be null or contain backends: list[str] and reason: str".to_string());
  }
  None
}

fn format_isoformat(datetime: OffsetDateTime) -> String {
  charliebot_core::timefmt::isoformat(datetime.to_offset(UtcOffset::UTC))
}

struct RouterOutput {
  status: ExitStatus,
  stdout: Vec<u8>,
  stderr: Vec<u8>,
}

async fn communicate(child: &mut Child, input: &[u8]) -> std::io::Result<RouterOutput> {
  let mut stdin = child.stdin.take().expect("router stdin is piped");
  let mut stdout = child.stdout.take().expect("router stdout is piped");
  let mut stderr = child.stderr.take().expect("router stderr is piped");
  let write = async move {
    let result = stdin.write_all(input).await;
    drop(stdin);
    match result {
      Ok(()) => Ok(()),
      Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
      Err(error) => Err(error),
    }
  };
  let read_stdout = async {
    let mut output = Vec::new();
    stdout.read_to_end(&mut output).await.map(|_| output)
  };
  let read_stderr = async {
    let mut output = Vec::new();
    stderr.read_to_end(&mut output).await.map(|_| output)
  };
  let (write_result, stdout_result, stderr_result, status_result) =
    tokio::join!(write, read_stdout, read_stderr, child.wait());
  write_result?;
  Ok(RouterOutput { status: status_result?, stdout: stdout_result?, stderr: stderr_result? })
}

fn parse_router_output(
  program: &str,
  output: RouterOutput,
  candidates: &[String],
) -> Result<RouterAnswer, RouterError> {
  let status_code =
    output.status.code().map_or_else(|| "signal".to_string(), |code| code.to_string());
  let stderr = stderr_tail(&output.stderr);
  if !output.status.success() {
    return Err(RouterError(format!(
      "backend router command {program} exited {status_code}; stderr: {stderr}"
    )));
  }
  let parsed: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
    RouterError(format!(
      "backend router command {program} exited {status_code} with stdout outside the router contract ({error}); stderr: {stderr}"
    ))
  })?;
  let object = parsed.as_object();
  let routed = object.and_then(|object| object.get(ROUTER_ROUTED_FIELD)).and_then(Value::as_bool);
  let backends = object
    .and_then(|object| object.get(ROUTER_BACKENDS_FIELD))
    .and_then(Value::as_array)
    .filter(|backends| backends.iter().all(Value::is_string));
  let reason = object.and_then(|object| object.get(ROUTER_REASON_FIELD)).and_then(Value::as_str);
  let (Some(routed), Some(backends), Some(reason)) = (routed, backends, reason) else {
    return Err(RouterError(format!(
      "backend router command {program} exited {status_code} with stdout outside the router contract \
       (routed: bool, backends: list[str], reason: str expected); stderr: {stderr}"
    )));
  };
  let backends = backends
    .iter()
    .map(|backend| backend.as_str().expect("backend element is a string").to_string())
    .collect::<Vec<_>>();
  if !routed && !backends.is_empty() {
    return Err(RouterError(format!(
      "backend router command {program} answered routed false with backends {backends:?}; stderr: {stderr}"
    )));
  }
  let unknown = backends.iter().filter(|backend| !candidates.contains(backend)).collect::<Vec<_>>();
  if !unknown.is_empty() {
    return Err(RouterError(format!(
      "backend router command {program} returned ids outside the candidates: {unknown:?}; stderr: {stderr}"
    )));
  }
  Ok(RouterAnswer { routed, backends, reason: reason.to_string() })
}

fn stderr_tail(stderr: &[u8]) -> String {
  let decoded = String::from_utf8_lossy(stderr);
  let trimmed = decoded.trim();
  let mut chars = trimmed.chars().rev().take(500).collect::<Vec<_>>();
  chars.reverse();
  chars.into_iter().collect()
}

fn kill_router_group(pid: u32) -> nix::Result<()> {
  match signal::killpg(
    Pid::from_raw(i32::try_from(pid).expect("process id fits pid_t")),
    Signal::SIGKILL,
  ) {
    Ok(()) | Err(Errno::ESRCH) => Ok(()),
    Err(error) => Err(error),
  }
}

struct RouterProcessGroupGuard {
  pid: u32,
}

impl Drop for RouterProcessGroupGuard {
  fn drop(&mut self) {
    if let Err(error) = kill_router_group(self.pid) {
      tracing::error!(target: AGENTS_LOG_TARGET, pid = self.pid, error = %error, "backend_router_group_cleanup_failed");
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::quota_ledger::{CooldownReason, DEFAULT_COOLDOWN, LedgerEntry, QuotaLedger};
  use crate::slot_reservation::ReservationTable;
  use crate::slot_selector::SelectionContext;
  use charliebot_core::config::{
    BackendOption, BackendsConfig, CallsConfig, PathsConfig, PoolConfig, PoolMember, PoolRule,
    Sections, ServerConfig, TelegramConfig, UiConfig,
  };
  use charliebot_core::event_types::{QUOTA_REASON_ACCESS_REFUSED, QUOTA_REASON_QUOTA_ERROR};
  use charliebot_core::slot::QuotaBucketKey;
  use serde_yaml::Mapping;
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::time::Duration as StdDuration;
  use time::Duration;

  /// The rotate pool that every selection test names.
  const POOL: &str = "light";

  /// Options `a`, `b` and `c`, and the rotate pool [`POOL`] over `members` in order.
  fn config(members: &[&str]) -> CharlieBotConfig {
    let options = ["a", "b", "c"]
      .into_iter()
      .map(|id| BackendOption {
        id: id.to_string(),
        label: id.to_string(),
        model: "synthetic-model".to_string(),
        prompt_overlay: None,
        billing: None,
        backend_type: "codex".to_string(),
        type_fields: Mapping::new(),
        visible: true,
      })
      .collect();
    let pools = vec![PoolConfig {
      id: POOL.to_string(),
      label: "Light".to_string(),
      rule: PoolRule::Rotate,
      members: members.iter().map(|member| PoolMember { backend: (*member).to_string() }).collect(),
      visible: true,
    }];
    CharlieBotConfig {
      charliebot_home: PathBuf::from("/synthetic/home"),
      headless_chrome_bin: "/synthetic/bin/chrome".to_string(),
      timezone: "UTC".to_string(),
      server: ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 18650,
        subprocess_buffer_limit_mb: 1,
        session_memory_max_mb: 0,
        session_swap_max_mb: 0,
        public_url: None,
        session_tasks_max: 0,
        min_free_disk_gib: 0,
        enable_session_cpu_weight: true,
        enable_session_io_weight: true,
        enable_local_work_guard: false,
        backend_check_exempt_files: Vec::new(),
        enable_foreground_guard_alert: false,
        enable_offline_shell: false,
      },
      paths: PathsConfig {
        workspace_dirs: Vec::new(),
        worktree_dir: "/synthetic/worktrees".to_string(),
        scratch_dir: "/synthetic/scripts".to_string(),
      },
      backends: BackendsConfig { routing: None, options, pools, calls: CallsConfig::default() },
      ui: UiConfig { home_services: Vec::new(), user_name: None, known_terms: Vec::new() },
      telegram: TelegramConfig { chat_id: None },
      remote_run: charliebot_core::config::RemoteRunConfig::default(),
      github: Default::default(),
      linear: Default::default(),
      accounts: charliebot_core::accounts::AccountsConfig::default(),
      sections: Sections::default(),
    }
  }

  fn select_id(
    pool: &BackendPool,
    cfg: &CharlieBotConfig,
    _caller: &str,
    exclude: &[&str],
  ) -> Option<String> {
    let mut ctx = SelectionContext::new(UtcDateTime::now());
    ctx.excluded_options = exclude.iter().map(|member| (*member).to_string()).collect();
    pool.selector(cfg).select(POOL, &ctx).unwrap().choice.map(|choice| choice.option.id)
  }

  fn peek_id(pool: &BackendPool, cfg: &CharlieBotConfig) -> Option<String> {
    let ctx = SelectionContext::new(UtcDateTime::now());
    pool.selector(cfg).peek(POOL, &ctx).unwrap().choice.map(|choice| choice.option.id)
  }

  fn ordered_id(
    pool: &BackendPool,
    cfg: &CharlieBotConfig,
    backends: &[&str],
    exclude: &[&str],
  ) -> Option<String> {
    let mut ctx = SelectionContext::new(UtcDateTime::now());
    ctx.excluded_options = exclude.iter().map(|member| (*member).to_string()).collect();
    let backends = backends.iter().map(|id| (*id).to_string()).collect::<Vec<_>>();
    pool.selector(cfg).ordered(&backends, &ctx).unwrap().map(|choice| choice.option.id)
  }

  fn exhausted(pool: &BackendPool, cfg: &CharlieBotConfig, backend_id: &str) -> String {
    pool
      .selector(cfg)
      .exhausted_message(backend_id, &SelectionContext::new(UtcDateTime::now()))
      .unwrap()
  }

  /// A pool whose owners hold no record and persist none: the selection tests never record.
  fn pool() -> BackendPool {
    let home = tempfile::tempdir().unwrap();
    pool_at(home.path())
  }

  /// A pool on a live home, for the tests that record a member out through the ledger.
  fn pool_at(home: &Path) -> BackendPool {
    BackendPool::new(
      Arc::new(RuntimeHooks::new()),
      Arc::new(QuotaLedger::open(home)),
      Arc::new(ReservationTable::new(true)),
      Arc::new(RotationPositions::default()),
    )
  }

  /// Hold `member` out with a quota error that resets at `reset`, or with the default cooldown when `reset` is `None`.
  fn record(pool: &BackendPool, _cfg: &CharlieBotConfig, member: &str, reset: Option<UtcDateTime>) {
    record_reason(pool, member, reset, CooldownReason::QuotaError, "synthetic quota error");
  }

  fn record_reason(
    pool: &BackendPool,
    member: &str,
    reset: Option<UtcDateTime>,
    reason: CooldownReason,
    detail: &str,
  ) -> LedgerEntry {
    pool
      .ledger()
      .record(
        QuotaBucketKey::Option { option_id: member.to_string() },
        reason,
        detail,
        reset,
        UtcDateTime::now(),
      )
      .unwrap()
  }

  /// The payload of a task-role routing request, as `route` builds it for a task.
  fn router_payload() -> Value {
    json!({"role": "task", "text": "implement", "candidates": [], "session_backend": null})
  }

  fn router_command(directory: &tempfile::TempDir, body: &str, arguments: &[&str]) -> Vec<String> {
    let path = directory.path().join("fake-router.sh");
    fs::write(&path, format!("set -eu\n{body}\n")).unwrap();
    let mut command = vec!["/bin/sh".to_string(), path.to_string_lossy().into_owned()];
    command.extend(arguments.iter().map(|argument| (*argument).to_string()));
    command
  }

  fn configured_router(cfg: &mut CharlieBotConfig, command: Vec<String>) {
    cfg.backends.routing = Some(charliebot_core::config::RoutingConfig { command });
  }

  #[test]
  fn rotation_follows_the_pool_order() {
    let cfg = config(&["a", "b", "c"]);
    let pool = pool();
    assert_eq!(
      (0..4).map(|_| select_id(&pool, &cfg, "test", &[]).unwrap()).collect::<Vec<_>>(),
      ["a", "b", "c", "a"]
    );
  }

  #[test]
  fn selection_skips_out_members_and_callers_exclusions() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b", "c"]);
    let pool = pool_at(home.path());
    record(&pool, &cfg, "a", None);
    assert_eq!(select_id(&pool, &cfg, "test", &["c"]), Some("b".to_string()));
    assert_eq!(select_id(&pool, &cfg, "test", &["b", "c"]), None);
  }

  #[test]
  fn a_member_the_owner_recorded_out_stays_out_after_a_rebuild_from_the_same_home() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b", "c"]);
    let pool = pool_at(home.path());
    record(&pool, &cfg, "a", None);

    let reloaded = pool_at(home.path());
    assert_eq!(select_id(&reloaded, &cfg, "test", &[]), Some("b".to_string()));
  }

  #[test]
  fn cooling_holds_to_the_reported_reset_and_a_sooner_reset_does_not_shorten_it() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a"]);
    let pool = pool_at(home.path());
    let reset = UtcDateTime::parse("2030-01-02T03:04:00Z").unwrap();
    record(&pool, &cfg, "a", Some(reset));
    assert_eq!(select_id(&pool, &cfg, "test", &[]), None);
    let sooner = UtcDateTime::parse("2000-01-02T03:04:00Z").unwrap();
    record(&pool, &cfg, "a", Some(sooner));
    assert_eq!(
      select_id(&pool, &cfg, "test", &[]),
      None,
      "the later end wins for a bucket that is already out"
    );
  }

  #[test]
  fn unknown_reset_uses_the_default_cooldown() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a"]);
    let pool = pool_at(home.path());
    let entry =
      record_reason(&pool, "a", None, CooldownReason::QuotaError, "synthetic quota error");
    let remaining = entry.out_until.into_inner() - OffsetDateTime::now_utc();
    assert!(remaining >= DEFAULT_COOLDOWN - Duration::seconds(5));
    assert!(remaining <= DEFAULT_COOLDOWN + Duration::seconds(5));
    assert_eq!(select_id(&pool, &cfg, "test", &[]), None);
  }

  #[test]
  fn a_refused_member_is_skipped_by_select_and_peek_and_listed_with_its_reason() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b"]);
    let pool = pool_at(home.path());
    record_reason(&pool, "a", None, CooldownReason::AccessRefused, "Failed to authenticate");
    assert_eq!(select_id(&pool, &cfg, "test", &[]), Some("b".to_string()));
    assert_eq!(peek_id(&pool, &cfg), Some("b".to_string()));

    record_reason(&pool, "b", None, CooldownReason::AccessRefused, "Failed to authenticate");
    let message = exhausted(&pool, &cfg, POOL);
    assert!(message.contains("- a: access_refused, recovers at "), "{message}");
    assert!(message.contains("- b: access_refused, recovers at "), "{message}");
  }

  #[test]
  fn exhausted_message_lists_each_member_and_why_it_is_out() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b"]);
    let pool = pool_at(home.path());
    record(&pool, &cfg, "a", Some(UtcDateTime::parse("2030-01-02T03:04:00Z").unwrap()));
    let message = exhausted(&pool, &cfg, POOL);
    assert!(message.starts_with("pool 'light' has no selectable member:\n"), "{message}");
    assert!(
      message.contains("\n- a: ") && message.contains("recovers at 2030-01-02T03:04"),
      "{message}"
    );
    assert!(message.contains("(synthetic quota error)"), "{message}");
    assert!(message.ends_with("\n- b: not selectable"), "{message}");
  }

  #[test]
  fn callers_share_the_out_records_and_rotation_position() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b", "c"]);
    let pool = pool_at(home.path());
    assert_eq!(select_id(&pool, &cfg, "caller-a", &[]), Some("a".to_string()));
    assert_eq!(select_id(&pool, &cfg, "caller-b", &[]), Some("b".to_string()));
    record(&pool, &cfg, "a", Some(UtcDateTime::parse("2030-01-02T03:04:00Z").unwrap()));
    assert_eq!(select_id(&pool, &cfg, "caller-b", &[]), Some("c".to_string()));
    assert_eq!(select_id(&pool, &cfg, "caller-a", &[]), Some("b".to_string()));
  }

  #[test]
  fn peek_names_the_member_select_would_pick_without_moving_the_rotation() {
    let cfg = config(&["a", "b", "c"]);
    let pool = pool();
    assert_eq!(peek_id(&pool, &cfg), Some("a".to_string()));
    assert_eq!(peek_id(&pool, &cfg), Some("a".to_string()));
    assert_eq!(select_id(&pool, &cfg, "test", &[]), Some("a".to_string()));
    assert_eq!(peek_id(&pool, &cfg), Some("b".to_string()));
  }

  #[test]
  fn a_route_order_takes_the_first_available_member() {
    let cfg = config(&["a", "b", "c"]);
    let pool = pool();
    assert_eq!(ordered_id(&pool, &cfg, &["b", "a"], &[]), Some("b".to_string()));
  }

  #[test]
  fn a_route_order_skips_out_and_excluded_members() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b", "c"]);
    let pool = pool_at(home.path());
    record(&pool, &cfg, "b", None);
    assert_eq!(ordered_id(&pool, &cfg, &["b", "a"], &[]), Some("a".to_string()));
    assert_eq!(ordered_id(&pool, &cfg, &["b", "a"], &["a"]), None);
  }

  #[test]
  fn a_route_order_shares_the_owner_state_with_selection() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b"]);
    let pool = pool_at(home.path());
    record(&pool, &cfg, "a", None);
    assert_eq!(select_id(&pool, &cfg, "test", &[]), Some("b".to_string()));
    assert_eq!(ordered_id(&pool, &cfg, &["a", "b"], &[]), Some("b".to_string()));
  }

  #[test]
  fn quota_error_patterns_match_case_insensitively() {
    for text in [
      "You've hit your usage limit. Upgrade to Pro.",
      "Budget has been exceeded! Current cost: 12.3, Max budget: 10",
      "Disk quota exceeded",
      "rate limit reached for this key",
      "HTTP 429 Too Many Requests",
      "API Error: 402 Insufficient Balance",
    ] {
      assert!(is_quota_error(text), "{text}");
    }
    for text in [
      "syntax error in the diff",
      "connection reset by peer",
      // A request id whose hex digits contain 429 is not a status code.
      "Error code: 400 - invalid request (request_id: 0b429c7d-1e2f-4a5b-8c9d-0e1f2a3b4c5d)",
      "Error code: 400 - invalid request (request id req_429ab)",
    ] {
      assert!(!is_quota_error(text), "{text}");
    }
  }

  #[test]
  fn a_spent_quota_text_is_one_verdict_and_a_temporary_text_is_not() {
    let aigw_402 = "API Error: 402 litellm.BadRequestError: OpenAIException - Insufficient Balance";
    assert!(is_spent_quota_error(aigw_402));
    assert!(!is_spent_quota_error("500 Internal Server Error: quota exhausted"));
    assert!(!is_spent_quota_error("Error code: 400 - invalid request"));
  }

  #[test]
  fn a_refusal_text_is_its_own_member_failure_and_a_request_error_is_not() {
    // The text of the review run that ended on the aigw gateway's model-access refusal.
    let refused = "Failed to authenticate. API Error: 401 Not allowed to access model due to tags configuration. \
                   Passed model=deepseek-flash and tags=['deepseek']";
    assert_eq!(classify_member_failure(refused, None), MemberFailure::AccessRefused);
    assert_eq!(
      classify_member_failure("API Error: 403 Forbidden: model access denied", None),
      MemberFailure::AccessRefused
    );
    assert_eq!(
      classify_member_failure("Failed to authenticate", None),
      MemberFailure::AccessRefused
    );

    for text in [
      "400 Bad Request",
      "API Error: 400 Bad Request",
      "API Error: 400 Bad Request (request_id: 401)",
      "API Error: 400 Bad Request (request_id: 403-abc)",
      "Error code: 400 - invalid request (request_id: 0b401c7d-1e2f-4a5b-8c9d-0e1f2a3b4c5d)",
      "Error code: 400 - invalid request (request id req_401ab)",
      "Error code: 403 - forbidden by the proxy",
    ] {
      assert_eq!(classify_member_failure(text, None), MemberFailure::Other, "{text}");
    }
  }

  #[test]
  fn the_shared_classification_keeps_each_member_failure_it_met_before() {
    assert_eq!(
      classify_member_failure("API Error: 402 Insufficient Balance", None),
      MemberFailure::Quota
    );
    assert_eq!(
      classify_member_failure("Claude account pool has no available account", Some(true)),
      MemberFailure::Quota
    );
    assert_eq!(
      classify_member_failure("500 Internal Server Error: quota exhausted", None),
      MemberFailure::Other
    );
    assert_eq!(classify_member_failure("at capacity", Some(false)), MemberFailure::Other);
    assert_eq!(classify_member_failure("the build broke", None), MemberFailure::Other);
    assert_eq!(MemberFailure::Quota.availability_reason(), Some(QUOTA_REASON_QUOTA_ERROR));
    assert_eq!(
      MemberFailure::AccessRefused.availability_reason(),
      Some(QUOTA_REASON_ACCESS_REFUSED)
    );
    assert_eq!(MemberFailure::Other.availability_reason(), None);
  }

  #[test]
  fn selecting_an_unknown_pool_id_fails() {
    let cfg = config(&["a"]);
    assert_eq!(
      pool()
        .selector(&cfg)
        .select("missing", &SelectionContext::new(UtcDateTime::now()))
        .unwrap_err()
        .to_string(),
      "backend 'missing' is not a backends.options or backends.pools id; valid ids: ['a', 'b', 'c', 'light']"
    );
  }

  #[test]
  fn a_routed_answer_names_exactly_one_id() {
    let cfg = config(&["a", "b"]);
    let answer = RouterAnswer {
      routed: true,
      backends: vec!["a".to_string(), "b".to_string()],
      reason: "two ids".to_string(),
    };
    let error = pool().decide(&cfg, "implement", answer).unwrap_err();
    assert!(error.to_string().contains("exactly one backend id, got 2"), "{error}");
  }

  #[test]
  fn a_routed_pool_id_runs_through_the_pool_and_a_cooling_option_is_cooling() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b"]);
    let pool = pool_at(home.path());
    let routed = pool
      .decide(
        &cfg,
        "implement",
        RouterAnswer { routed: true, backends: vec![POOL.to_string()], reason: "pool".to_string() },
      )
      .unwrap();
    assert!(
      matches!(routed.target, RouteTarget::Backend(ref id) if id == POOL),
      "{:?}",
      routed.target
    );

    record(&pool, &cfg, "b", Some(UtcDateTime::parse("2030-01-02T03:04:00Z").unwrap()));
    let cooling = pool
      .decide(
        &cfg,
        "implement",
        RouterAnswer {
          routed: true,
          backends: vec!["b".to_string()],
          reason: "option".to_string(),
        },
      )
      .unwrap();
    assert!(
      matches!(cooling.target, RouteTarget::Cooling(ref id) if id == "b"),
      "{:?}",
      cooling.target
    );
    assert!(
      cooling.route.reason.ends_with("b cooling; ran on the default path"),
      "{}",
      cooling.route.reason
    );
  }

  #[test]
  fn routed_model_and_singleton_pool_share_availability_filtering() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a"]);
    let pool = pool_at(home.path());
    for backend_id in ["a", POOL] {
      let routed = pool
        .decide(
          &cfg,
          "implement",
          RouterAnswer {
            routed: true,
            backends: vec![backend_id.to_string()],
            reason: "routine".to_string(),
          },
        )
        .unwrap();
      assert!(
        matches!(routed.target, RouteTarget::Backend(ref id) if id == backend_id),
        "{backend_id}: {:?}",
        routed.target
      );
    }

    record(&pool, &cfg, "a", Some(UtcDateTime::parse("2030-01-02T03:04:00Z").unwrap()));
    for backend_id in ["a", POOL] {
      let routed = pool
        .decide(
          &cfg,
          "implement",
          RouterAnswer {
            routed: true,
            backends: vec![backend_id.to_string()],
            reason: "routine".to_string(),
          },
        )
        .unwrap();
      assert!(
        matches!(routed.target, RouteTarget::Cooling(ref id) if id == backend_id),
        "{backend_id}: {:?}",
        routed.target
      );
      assert!(routed.route.reason.contains("cooling"), "{backend_id}: {}", routed.route.reason);
    }
  }

  #[test]
  fn a_model_and_singleton_pool_call_target_share_filtering_and_exhaustion() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a"]);
    let pool = Arc::new(pool_at(home.path()));
    for backend_id in ["a", POOL] {
      let target = CallTarget::Backend(backend_id.to_string());
      let mut attempts = one_shot_members(&cfg, Arc::clone(&pool), "probe", Some(&target));
      assert_eq!(attempts.next().unwrap().unwrap().option.id, "a", "{backend_id}");
    }

    record(&pool, &cfg, "a", Some(UtcDateTime::parse("2030-01-02T03:04:00Z").unwrap()));
    for backend_id in ["a", POOL] {
      let target = CallTarget::Backend(backend_id.to_string());
      let mut attempts = one_shot_members(&cfg, Arc::clone(&pool), "probe", Some(&target));
      let error = attempts.next().unwrap().unwrap_err().to_string();
      assert!(
        error.contains("no selectable member") && error.contains("- a: quota_error"),
        "{backend_id}: {error}"
      );
    }
  }

  #[test]
  fn three_workers_routed_to_a_rotate_pool_take_its_three_members_in_turn() {
    let home = tempfile::tempdir().unwrap();
    let cfg = config(&["a", "b", "c"]);
    let pool = pool_at(home.path());
    let picked = (0..3)
      .map(|_| {
        let routed = pool
          .decide(
            &cfg,
            "implement",
            RouterAnswer {
              routed: true,
              backends: vec![POOL.to_string()],
              reason: "routine".to_string(),
            },
          )
          .unwrap();
        assert!(
          matches!(routed.target, RouteTarget::Backend(ref id) if id == POOL),
          "{:?}",
          routed.target
        );
        select_id(&pool, &cfg, "worker", &[]).unwrap()
      })
      .collect::<Vec<_>>();
    assert_eq!(picked, ["a", "b", "c"]);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn router_returns_its_order_and_reason() {
    let directory = tempfile::tempdir().unwrap();
    let command = router_command(
      &directory,
      "cat >/dev/null\nprintf '%s' '{\"routed\":true,\"backends\":[\"b\",\"a\"],\"reason\":\"ranked\"}'",
      &[],
    );
    let mut cfg = config(&["a", "b"]);
    configured_router(&mut cfg, command);

    let answer = pool()
      .route(&cfg, "implement", "design task", &["a".to_string(), "b".to_string()], Some("a"))
      .await
      .unwrap();
    assert_eq!(
      answer,
      RouterAnswer {
        routed: true,
        backends: vec!["b".to_string(), "a".to_string()],
        reason: "ranked".to_string()
      }
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn router_receives_role_text_session_backend_and_each_cooling_deadline() {
    let directory = tempfile::tempdir().unwrap();
    let capture = directory.path().join("stdin.json");
    let capture_text = capture.to_string_lossy().into_owned();
    let command = router_command(
      &directory,
      "cat > \"$1\"\nprintf '%s' '{\"routed\":true,\"backends\":[],\"reason\":\"captured\"}'",
      &[&capture_text],
    );
    let mut cfg = config(&["a", "b"]);
    configured_router(&mut cfg, command);
    let home = tempfile::tempdir().unwrap();
    let pool = pool_at(home.path());
    record(&pool, &cfg, "a", Some(UtcDateTime::parse("2030-01-02T03:04:00Z").unwrap()));
    record(&pool, &cfg, "b", Some(UtcDateTime::parse("2000-01-02T03:04:00Z").unwrap()));

    let answer = pool
      .route(&cfg, "thread", "untrimmed thread", &["a".to_string(), "b".to_string()], Some("b"))
      .await
      .unwrap();
    assert_eq!(answer.reason, "captured");
    let request: Value = serde_json::from_slice(&fs::read(capture).unwrap()).unwrap();
    assert_eq!(request["role"], "thread");
    assert_eq!(request["text"], "untrimmed thread");
    assert_eq!(request["session_backend"], "b");
    assert_eq!(
      request["candidates"],
      serde_json::json!([
        {"id": "a", "cooling_until": "2030-01-02T03:04:00+00:00"},
        {"id": "b", "cooling_until": null},
      ])
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn router_failures_surface_start_exit_contract_unknown_id_and_timeout() {
    let pool = pool();
    let candidates = ["a".to_string(), "b".to_string()];

    let missing = pool
      .route_command(
        &["/synthetic/missing-router".to_string()],
        router_payload(),
        &candidates,
        StdDuration::from_secs(1),
      )
      .await
      .unwrap_err();
    assert!(missing.to_string().contains("missing-router"));

    let directory = tempfile::tempdir().unwrap();
    let command =
      router_command(&directory, "cat >/dev/null\nprintf '%s' 'router boom' >&2\nexit 3", &[]);
    let exited = pool
      .route_command(&command, router_payload(), &candidates, StdDuration::from_secs(1))
      .await
      .unwrap_err();
    assert!(exited.to_string().contains("exited 3") && exited.to_string().contains("router boom"));

    let command = router_command(&directory, "cat >/dev/null\nprintf '%s' 'not json'", &[]);
    let malformed = pool
      .route_command(&command, router_payload(), &candidates, StdDuration::from_secs(1))
      .await
      .unwrap_err();
    assert!(malformed.to_string().contains("stdout outside the router contract"));

    // An answer without the routed flag is the old form, and the contract names the flag.
    let command = router_command(
      &directory,
      "cat >/dev/null\nprintf '%s' '{\"backends\":[\"a\"],\"reason\":\"old form\"}'",
      &[],
    );
    let without_routed = pool
      .route_command(&command, router_payload(), &candidates, StdDuration::from_secs(1))
      .await
      .unwrap_err();
    assert!(without_routed.to_string().contains("routed: bool"));

    let command = router_command(
      &directory,
      "cat >/dev/null\nprintf '%s' '{\"routed\":false,\"backends\":[\"a\"],\"reason\":\"contradiction\"}'",
      &[],
    );
    let unrouted_with_backends = pool
      .route_command(&command, router_payload(), &candidates, StdDuration::from_secs(1))
      .await
      .unwrap_err();
    assert!(unrouted_with_backends.to_string().contains("routed false"));

    let command = router_command(
      &directory,
      "cat >/dev/null\nprintf '%s' '{\"routed\":true,\"backends\":[\"ghost\"],\"reason\":\"unknown\"}'",
      &[],
    );
    let unknown = pool
      .route_command(&command, router_payload(), &candidates, StdDuration::from_secs(1))
      .await
      .unwrap_err();
    assert!(unknown.to_string().contains("ghost"));

    let command = router_command(&directory, "cat >/dev/null\nsleep 5", &[]);
    let timeout = pool
      .route_command(&command, router_payload(), &candidates, StdDuration::from_millis(100))
      .await
      .unwrap_err();
    assert!(timeout.to_string().contains("timed out"));
  }

  #[test]
  fn router_timeout_stays_below_the_delegate_http_timeout() {
    assert_eq!(ROUTER_TIMEOUT_SECONDS, 25);
    const { assert!(ROUTER_TIMEOUT_SECONDS < 30) };
  }
}
