//! Claude logins as the pool sees them: the configured logins and their credentials, the rate-limit readings each
//! login's events and usage panel report, and the transcripts a run moves between logins.
//!
//! The pool's selection, its rejection holds and its reservations live in the agents crate, one flat selector over the
//! quota ledger and the reservation table. This module supplies the Claude-specific inputs those read, and no selection
//! of its own.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use glob::Pattern;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::fs::{File, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::UNIX_EPOCH;
use tokio::sync::{Notify, OnceCell};

use anyhow::{Context, anyhow};
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::backend_types;
use charliebot_core::claude_credentials;
pub(crate) use charliebot_core::claude_credentials::token_expiry;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{
  RATE_LIMIT_IS_USING_OVERAGE, RATE_LIMIT_RESETS_AT, RATE_LIMIT_STATUS, RATE_LIMIT_STATUS_REJECTED,
  RATE_LIMIT_TYPE,
};
use charliebot_core::fsutil;
use charliebot_core::model_id;
use charliebot_core::paths;
use charliebot_core::proc_identity;
use charliebot_core::text_repr::is_truthy;
use charliebot_services::account_usage::{ALL_MODELS, QuotaWindowReading};
use charliebot_services::backend::{IMPROVE_TOKEN_MIN_SECONDS, LaunchContext};
use charliebot_services::usage::{self, FIVE_HOUR_WINDOW_MINUTES};
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;
use time::OffsetDateTime;

use super::login_dirs;
use super::renewal_locks::RenewalLocks;
use super::time_stamps::{to_utc_datetime, unix_seconds};
use crate::shared::usage_io;

pub const WARNING_UTILIZATION: f64 = usage::WARNING_UTILIZATION;
pub const GUARD_REFUSAL_MARKER: &str = "refusing to overwrite newer transcript";
pub const PROBE_TAIL_BYTES: u64 = 16 * 1024;

/// The access bits a transcript's sibling is created with. The copy then takes the source's own bits, as `fs::copy`
/// does, so the published file carries the source's mode.
const SIBLING_MODE: u32 = 0o600;

#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitReading {
  pub at: UtcDateTime,
  pub utilization: f64,
  /// The same observation's five-hour utilization, when the observation read that window.
  pub five_hour: Option<f64>,
  /// Every window the event reported, with its utilization and reset.
  pub windows: Vec<QuotaWindowReading>,
}

#[derive(Clone, Debug)]
struct PanelReading {
  at: UtcDateTime,
  windows: Vec<Value>,
}

#[derive(Default)]
struct Readings {
  event: HashMap<String, RateLimitReading>,
  // Partial events can omit a limit that an earlier event established after the panel sample.
  live_five_hour: HashMap<String, (UtcDateTime, QuotaWindowReading)>,
  panel: HashMap<String, PanelReading>,
  login_notified: HashSet<String>,
}

/// The process-wide state of the quota accounts, kept on the shared [`ClaudeAccountState`]: the User-Agent the probe
/// resolved, and the warnings already logged.
#[derive(Default)]
pub struct QuotaState {
  pub(super) user_agent: OnceCell<String>,
  pub(super) warned: std::sync::Mutex<Warned>,
}

#[derive(Default)]
pub(super) struct Warned {
  /// The credentials warnings already logged: one `(event, credentials path)` pair each. A read of a path that
  /// returns a token forgets its pairs.
  pub(super) credentials: HashSet<(&'static str, PathBuf)>,
  /// The unrecognized limit shapes already warned about: one `(account, slot, reason)` triple each, so a shape
  /// logs once per process.
  pub(super) limit_shapes: HashSet<(String, String, String)>,
}

/// The Claude logins' observed usage: the panel's windows and the live rate-limit events. Rejections and cooldowns are
/// held by the quota ledger, and reservations by the reservation table. A placement takes `pool_choice` before it
/// reads either to choose a login.
#[derive(Default)]
pub struct ClaudeAccountState {
  readings: std::sync::Mutex<Readings>,
  /// Makes one placement's choice of a login and its reservation a single step against every other placement's. No login
  /// renewal runs under it, so a start that renews nothing never waits for one.
  pub(super) pool_choice: tokio::sync::Mutex<()>,
  /// Taken by keyed placements only, and always before `pool_choice`. A keyed placement holds it from its reading of the
  /// logins that live keyed rounds use, through its renewals, to its own reservation. So no keyed round reserves a login
  /// that another placement's renewal can still revoke. The renewal thread owns it while it renews, so a cancelled
  /// placement releases it only once its renewals have ended.
  pub(super) keyed_placement: Arc<tokio::sync::Mutex<()>>,
  /// The logins that a keyed placement is renewing now.
  pub(super) renewal_locks: Arc<RenewalLocks>,
  pub quota: QuotaState,
  /// Woken after each change to a login's live usage, rejection or refused authentication, so the usage panel can
  /// broadcast the change without waiting for its next poll.
  pub changed: Arc<Notify>,
  /// The reservation table of the backend pool, bound at startup. The usage panel reads each login's reserved share from
  /// it, the same table the selection reads.
  reservations: OnceLock<Arc<ReservationTable>>,
}

impl ClaudeAccountState {
  pub fn new() -> Self {
    Self::default()
  }

  /// Bind the reservation table of the backend pool. Binding the table already bound is a no-op, and binding another
  /// table is refused.
  pub fn bind_reservations(&self, table: Arc<ReservationTable>) -> anyhow::Result<()> {
    if let Some(bound) = self.reservations.get() {
      anyhow::ensure!(
        Arc::ptr_eq(bound, &table),
        "the Claude login reservations are already bound to another pool"
      );
      return Ok(());
    }
    self
      .reservations
      .set(table)
      .map_err(|_| anyhow!("the Claude login reservations are already bound"))
  }

  /// The reservation table of the backend pool, once bound.
  pub fn reservations(&self) -> Option<&Arc<ReservationTable>> {
    self.reservations.get()
  }
}

pub fn now_or(now: Option<UtcDateTime>) -> UtcDateTime {
  now.unwrap_or_else(UtcDateTime::now)
}

pub fn pool(cfg: &CharlieBotConfig) -> anyhow::Result<Vec<ClaudeAccount>> {
  let accounts = &cfg.accounts;
  accounts
    .claude
    .iter()
    .map(|account| {
      Ok(ClaudeAccount {
        label: account.label.clone(),
        config_dir: expand_account_path(&account.config_dir)?.to_string_lossy().into_owned(),
      })
    })
    .collect()
}

fn expand_account_path(value: &str) -> anyhow::Result<PathBuf> {
  let home = paths::process_home_text().ok();
  login_dirs::config_dir_path(value, home.as_deref())
}

pub fn is_pooled(option: &BackendOption, cfg: &CharlieBotConfig) -> bool {
  option.backend_type == backend_types::CC_CLAUDE && !cfg.accounts.claude.is_empty()
}

pub fn account_by_label(
  cfg: &CharlieBotConfig,
  label: Option<&str>,
) -> anyhow::Result<Option<ClaudeAccount>> {
  let Some(label) = label.filter(|label| !label.is_empty()) else {
    return Ok(None);
  };
  Ok(pool(cfg)?.into_iter().find(|account| account.label == label))
}

pub fn credentials_present(account: &ClaudeAccount) -> bool {
  oauth_with_access_token(account).is_some()
}

/// The `claudeAiOauth` object of a login's credentials, when the file is readable JSON that holds an access token.
/// `None` covers each case that `credentials_present` reports as absent.
pub(crate) fn oauth_with_access_token(account: &ClaudeAccount) -> Option<Value> {
  claude_credentials::read_oauth(Path::new(&account.config_dir)).ok().flatten()
}

/// The reason of a login that a keyed round cannot start on: its access token lives less than
/// `IMPROVE_TOKEN_MIN_SECONDS`.
pub const LESS_THAN_ROUND_MINIMUM: &str = "less_than_round_minimum";

/// One login that a keyed round cannot start on. `reason` is `LESS_THAN_ROUND_MINIMUM`, or the credentials field whose
/// expiry is unusable. `expires_at` is the access token's expiry, when the credentials state a usable one.
#[derive(Debug, PartialEq)]
pub struct ShortTokenLogin {
  pub label: String,
  pub reason: &'static str,
  pub expires_at: Option<UtcDateTime>,
}

/// The logins that a keyed round cannot start on. Each login's credentials are read once: a login whose
/// access token lives less than `IMPROVE_TOKEN_MIN_SECONDS`, or whose expiry is unusable, is short. A login without an
/// access token is unhealthy rather than short. The improve launcher checks the same life before the round starts.
pub fn short_token_logins(
  cfg: &CharlieBotConfig,
  now: Option<UtcDateTime>,
) -> anyhow::Result<Vec<ShortTokenLogin>> {
  let moment = now_or(now);
  let mut short = Vec::new();
  for account in pool(cfg)? {
    let Some(oauth) = oauth_with_access_token(&account) else {
      continue;
    };
    let login = match token_expiry(&oauth) {
      Ok(expires_at) => {
        let remaining =
          expires_at.into_inner().unix_timestamp() - moment.into_inner().unix_timestamp();
        if remaining >= IMPROVE_TOKEN_MIN_SECONDS as i64 {
          continue;
        }
        ShortTokenLogin {
          label: account.label,
          reason: LESS_THAN_ROUND_MINIMUM,
          expires_at: Some(expires_at),
        }
      }
      Err(reason) => ShortTokenLogin { label: account.label, reason, expires_at: None },
    };
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      account = %login.label,
      reason = login.reason,
      minimum_seconds = IMPROVE_TOKEN_MIN_SECONDS,
      "claude_account_excluded_for_improve_token_life"
    );
    short.push(login);
  }
  Ok(short)
}

/// The `HH:MM UTC` clock of a time, as a refusal states it.
pub fn clock_text(value: UtcDateTime) -> String {
  format!("{:02}:{:02} UTC", value.into_inner().hour(), value.into_inner().minute())
}

/// The short logins with their token expiries, as a refusal names them: `label token expires HH:MM UTC`, or `label
/// token expired HH:MM UTC` once the expiry has passed. A login without a usable expiry names its reason instead.
pub fn short_token_clause(short: &[ShortTokenLogin], now: UtcDateTime) -> String {
  short
    .iter()
    .map(|login| match login.expires_at {
      Some(expires_at) if expires_at.into_inner() > now.into_inner() => {
        format!("{} token expires {}", login.label, clock_text(expires_at))
      }
      Some(expires_at) => format!("{} token expired {}", login.label, clock_text(expires_at)),
      None => format!("{} ({})", login.label, login.reason),
    })
    .collect::<Vec<_>>()
    .join(", ")
}

pub fn login_notice_due(state: &ClaudeAccountState, label: &str, unhealthy: bool) -> bool {
  let mut readings = state.readings.lock().expect("Claude account state is not poisoned");
  if !unhealthy {
    readings.login_notified.remove(label);
    return false;
  }
  readings.login_notified.insert(label.to_string())
}

/// Record one login's rate-limit event: its reading. The rejection the event states is [`rejection_of`].
pub fn observe_rate_limit(
  state: &ClaudeAccountState,
  label: &str,
  info: &Value,
  now: Option<UtcDateTime>,
) -> Option<RateLimitReading> {
  let moment = now_or(now);
  let windows = super::claude_streamed_usage::event_windows(info);
  let values = windows.iter().map(|window| window.utilization).collect::<Vec<_>>();
  let five_hour = windows
    .iter()
    .filter(|window| {
      window.window_minutes
        == Some(u32::try_from(FIVE_HOUR_WINDOW_MINUTES).expect("five-hour window fits"))
    })
    .map(|window| window.utilization)
    .reduce(f64::max);
  let rejected =
    info.get(RATE_LIMIT_STATUS).and_then(Value::as_str) == Some(RATE_LIMIT_STATUS_REJECTED);
  if values.is_empty() && !rejected {
    return None;
  }
  let utilization = values.into_iter().reduce(f64::max).unwrap_or(1.0);
  let reading = RateLimitReading { at: moment, utilization, five_hour, windows };
  let mut readings = state.readings.lock().expect("Claude account state is not poisoned");
  if let Some(window) = reading.windows.iter().find(|window| {
    window.scope == ALL_MODELS
      && window.window_minutes.map(u64::from) == Some(FIVE_HOUR_WINDOW_MINUTES)
      && window.resets_at.is_none_or(|reset| reset > moment)
  }) {
    readings.live_five_hour.insert(label.to_string(), (moment, window.clone()));
  }
  readings.event.insert(label.to_string(), reading.clone());
  drop(readings);
  state.changed.notify_one();
  Some(reading)
}

/// A login's rejection as a rate-limit event states it: the quota scope it holds out, and when it resets. `resets_at`
/// is `None` when the event names no reset, and the ledger then holds the scope for its default cooldown.
#[derive(Clone, Debug, PartialEq)]
pub struct Rejection {
  /// The bucket scope the rejection holds: [`ALL_MODELS`] for the whole login, else the model's family.
  pub scope: String,
  pub resets_at: Option<UtcDateTime>,
  /// Whether the run keeps drawing on the login's overage past the rejected window, so its use is pay-as-you-go.
  pub overage: bool,
}

/// The rejection a rate-limit event for `model` states, or `None` when the event is not a rejection. A rejection holds the
/// whole login only when the login's five-hour or weekly window is spent. Otherwise, including a rejection of one model's
/// own window, it holds the model's family, so the other models of the login stay selectable.
pub fn rejection_of(info: &Value, model: Option<&str>) -> Option<Rejection> {
  let rejected =
    info.get(RATE_LIMIT_STATUS).and_then(Value::as_str) == Some(RATE_LIMIT_STATUS_REJECTED);
  if !rejected {
    return None;
  }
  let whole_login = match info
    .get("unifiedWindows")
    .and_then(Value::as_object)
    .filter(|windows| !windows.is_empty())
  {
    Some(windows) => ["five_hour", "seven_day"]
      .into_iter()
      .filter_map(|name| windows.get(name)?.get("utilization")?.as_f64())
      .any(|utilization| utilization >= 1.0),
    None => matches!(
      info.get(RATE_LIMIT_TYPE).and_then(Value::as_str),
      None | Some("five_hour" | "seven_day")
    ),
  };
  let scope = if whole_login { ALL_MODELS.to_string() } else { rejection_key(model) };
  let resets_at = info.get(RATE_LIMIT_RESETS_AT).and_then(Value::as_f64).map(unix_seconds);
  let overage = info.get(RATE_LIMIT_IS_USING_OVERAGE).and_then(Value::as_bool).unwrap_or(false);
  Some(Rejection { scope, resets_at, overage })
}

/// The rejection key of `model`: its family, or [`ALL_MODELS`] when the model names no family.
fn rejection_key(model: Option<&str>) -> String {
  let family = model_id::family(model);
  if family.is_empty() { ALL_MODELS.to_string() } else { family }
}

/// Whether a model-scoped window's `scope` names the model `family`. The account-wide scope names no family, and an
/// empty family matches nothing.
pub(crate) fn family_scope_matches(scope: &str, family: &str) -> bool {
  scope != ALL_MODELS && !family.is_empty() && scope.to_lowercase().contains(family)
}

/// One login's panel sample and windows, with the time of its latest live usage event.
pub fn observations(state: &ClaudeAccountState, label: &str) -> Option<(UtcDateTime, Vec<Value>)> {
  let readings = state.readings.lock().expect("Claude account state is not poisoned");
  let panel = readings.panel.get(label)?;
  Some((panel.at, panel.windows.clone()))
}

pub(super) fn five_hour_since_panel(
  state: &ClaudeAccountState,
  label: &str,
  sampled_at: UtcDateTime,
) -> Option<QuotaWindowReading> {
  let readings = state.readings.lock().expect("Claude account state is not poisoned");
  let (at, window) = readings.live_five_hour.get(label)?;
  (*at > sampled_at).then(|| window.clone())
}

/// The newest rate-limit event observed for `label`, if any.
pub fn event_reading(state: &ClaudeAccountState, label: &str) -> Option<RateLimitReading> {
  state.readings.lock().expect("Claude account state is not poisoned").event.get(label).cloned()
}

pub fn observe_usage_panel(state: &ClaudeAccountState, label: &str, usage_data: &Value) {
  let Some(windows) = usage_data.get(usage::PANEL_WINDOWS).and_then(Value::as_array) else {
    return;
  };
  let at = usage_data
    .get(usage::PANEL_FETCHED_AT)
    .and_then(Value::as_str)
    .and_then(|value| UtcDateTime::parse(value).ok())
    .unwrap_or_else(UtcDateTime::now);
  state.readings.lock().expect("Claude account state is not poisoned").panel.insert(
    label.to_string(),
    PanelReading {
      at,
      windows: windows.iter().filter(|window| window.is_object()).cloned().collect(),
    },
  );
}

fn panel_scope_matches(window: &Value, family: &str) -> bool {
  let scope = window.get(usage::PANEL_SCOPE_LABEL);
  if !scope.is_some_and(is_truthy) {
    return true;
  }
  let scope = scope
    .and_then(Value::as_str)
    .map_or_else(
      || scope.expect("the early return above leaves the label present").to_string(),
      str::to_string,
    )
    .to_lowercase();
  family_scope_matches(&scope, family)
}

fn live_windows<'a>(
  reading: &'a PanelReading,
  model: Option<&str>,
  now: UtcDateTime,
) -> Vec<&'a Value> {
  let family = model_id::family(model);
  reading
    .windows
    .iter()
    .filter(|window| {
      !usage::panel_window_expired(window, reading.at, now) && panel_scope_matches(window, &family)
    })
    .collect()
}

fn panel_reading(
  reading: &PanelReading,
  model: Option<&str>,
  now: UtcDateTime,
) -> Option<RateLimitReading> {
  let windows = live_windows(reading, model, now);
  let utilization = windows
    .iter()
    .filter_map(|window| window.get(usage::PANEL_UTILIZATION).and_then(Value::as_f64))
    .map(|value| value / 100.0)
    .reduce(f64::max)?;
  let five_hour = windows
    .iter()
    .filter(|window| {
      window.get(usage::PANEL_WINDOW_MINUTES).and_then(Value::as_i64)
        == Some(FIVE_HOUR_WINDOW_MINUTES as i64)
    })
    .filter_map(|window| window.get(usage::PANEL_UTILIZATION).and_then(Value::as_f64))
    .map(|value| value / 100.0)
    .reduce(f64::max);
  Some(RateLimitReading { at: reading.at, utilization, five_hour, windows: Vec::new() })
}

fn newest_reading(
  left: Option<RateLimitReading>,
  right: Option<RateLimitReading>,
) -> Option<RateLimitReading> {
  match (left, right) {
    (None, value) | (value, None) => value,
    (Some(left), Some(right)) => Some(if left.at >= right.at { left } else { right }),
  }
}

pub fn latest_reading(
  state: &ClaudeAccountState,
  label: &str,
  model: Option<&str>,
  now: Option<UtcDateTime>,
) -> Option<RateLimitReading> {
  let moment = now_or(now);
  let readings = state.readings.lock().expect("Claude account state is not poisoned");
  let panel = readings.panel.get(label);
  let general = newest_reading(
    readings.event.get(label).cloned(),
    panel.and_then(|value| panel_reading(value, None, moment)),
  );
  let Some(model) = model else {
    return general;
  };
  let Some(panel) = panel else {
    return general;
  };
  if !live_windows(panel, Some(model), moment)
    .iter()
    .any(|window| window.get(usage::PANEL_SCOPE_LABEL).is_some_and(is_truthy))
  {
    return general;
  }
  let Some(scoped) = panel_reading(panel, Some(model), moment) else {
    return general;
  };
  Some(RateLimitReading {
    at: general.as_ref().map_or(scoped.at, |reading| reading.at.max(scoped.at)),
    utilization: general
      .as_ref()
      .map_or(scoped.utilization, |reading| reading.utilization.max(scoped.utilization)),
    five_hour: match (general.as_ref().and_then(|reading| reading.five_hour), scoped.five_hour) {
      (Some(left), Some(right)) => Some(left.max(right)),
      (left, right) => left.or(right),
    },
    windows: general.as_ref().map_or_else(Vec::new, |reading| reading.windows.clone()),
  })
}

/// The login whose credentials directory the process `pid` carries as `CLAUDE_CONFIG_DIR` in its environment.
pub fn process_login(cfg: &CharlieBotConfig, pid: u32) -> anyhow::Result<Option<ClaudeAccount>> {
  let data = match proc_identity::read_environ(pid) {
    Ok(data) => data,
    Err(_) => return Ok(None),
  };
  let prefix = format!("{}=", login_dirs::CLAUDE_CONFIG_DIR_ENV);
  let Some(config_dir) = data
    .split(|byte| *byte == 0)
    .filter_map(|entry| String::from_utf8(entry.to_vec()).ok())
    .find_map(|entry| entry.strip_prefix(&prefix).map(str::to_string))
  else {
    return Ok(None);
  };
  let config_dir = PathBuf::from(config_dir);
  Ok(pool(cfg)?.into_iter().find(|account| {
    expand_account_path(&account.config_dir).is_ok_and(|expanded| expanded == config_dir)
  }))
}

/// The dedup key of a placement: the task-tree Run id, or the session id when the run records none.
pub fn run_key(ctx: &LaunchContext) -> String {
  ctx.run_id.clone().filter(|run_id| !run_id.is_empty()).unwrap_or_else(|| {
    ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").id.clone()
  })
}

/// The transcripts a config directory holds for `session_id`: `projects/<slug>/<session_id>.jsonl`. The config root is
/// a literal path, and the session id joins the pattern unescaped, so its glob characters take effect.
pub fn transcript_matches(config_dir: &Path, session_id: &str) -> anyhow::Result<Vec<PathBuf>> {
  let root =
    expand_account_path(&config_dir.to_string_lossy())?.join(login_dirs::PROJECTS_DIR_NAME);
  let pattern = format!("{}/*/{session_id}.jsonl", Pattern::escape(&root.to_string_lossy()));
  let mut matches = Vec::new();
  for entry in glob::glob(&pattern)
    .with_context(|| format!("reading transcript projects {}", root.display()))?
  {
    let path = entry.with_context(|| format!("reading transcript projects {}", root.display()))?;
    if path.is_file() {
      matches.push(path);
    }
  }
  matches.sort();
  Ok(matches)
}

pub fn transcript_path(config_dir: &Path, session_id: &str) -> anyhow::Result<Option<PathBuf>> {
  Ok(transcript_matches(config_dir, session_id)?.into_iter().next())
}

pub fn is_newer_transcript_refusal(error: &anyhow::Error) -> bool {
  error.to_string().contains(GUARD_REFUSAL_MARKER)
}

fn file_mtime_ns(path: &Path) -> anyhow::Result<i128> {
  let modified = fs::metadata(path)?.modified()?;
  let duration =
    modified.duration_since(UNIX_EPOCH).map_err(|error| anyhow!("invalid file mtime: {error}"))?;
  Ok(duration.as_nanos() as i128)
}

fn file_size(path: &Path) -> anyhow::Result<u64> {
  Ok(fs::metadata(path)?.len())
}

fn dst_holds_newer_transcript(src: &Path, dst: &Path) -> anyhow::Result<bool> {
  if !dst.exists() {
    return Ok(false);
  }
  let src_time = file_mtime_ns(src)?;
  let dst_time = file_mtime_ns(dst)?;
  Ok(dst_time > src_time || (dst_time == src_time && file_size(dst)? > file_size(src)?))
}

fn iso_mtime(path: &Path) -> anyhow::Result<String> {
  let modified = fs::metadata(path)?.modified()?;
  let duration =
    modified.duration_since(UNIX_EPOCH).map_err(|error| anyhow!("invalid file mtime: {error}"))?;
  let nanos = i64::try_from(duration.as_nanos())
    .context("file mtime is outside the supported timestamp range")?;
  Ok(
    to_utc_datetime(OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos))?)
      .to_isoformat_text(),
  )
}

fn refusal_detail(src: &Path, dst: &Path) -> anyhow::Result<String> {
  Ok(format!(
    "dst {} (mtime {}, size {}) vs src {} (mtime {}, size {})",
    dst.display(),
    iso_mtime(dst)?,
    file_size(dst)?,
    src.display(),
    iso_mtime(src)?,
    file_size(src)?
  ))
}

fn walk_files(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut files = usage_io::walk_files(root, |entry| entry.path().is_file())
    .with_context(|| format!("reading sidecar {}", root.display()))?;
  files.sort();
  Ok(files)
}

fn sidecar_files(root: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
  if !root.is_dir() {
    return Ok(BTreeSet::new());
  }
  Ok(
    walk_files(root)?
      .into_iter()
      .filter(|path| !path.file_name().is_some_and(fsutil::is_sibling_name))
      .map(|path| path.strip_prefix(root).expect("walked path is under root").to_path_buf())
      .collect(),
  )
}

fn path_list_repr(paths: impl IntoIterator<Item = PathBuf>) -> String {
  let values = paths.into_iter().map(|path| format!("'{}'", path.display())).collect::<Vec<_>>();
  format!("[{}]", values.join(", "))
}

fn sidecar_file_diff(src: &Path, dst: &Path) -> anyhow::Result<String> {
  let src_files = sidecar_files(src)?;
  let dst_files = sidecar_files(dst)?;
  let mut parts = Vec::new();
  let missing = src_files.difference(&dst_files).cloned().collect::<Vec<_>>();
  if !missing.is_empty() {
    parts.push(format!("missing at dst: {}", path_list_repr(missing)));
  }
  let extra = dst_files.difference(&src_files).cloned().collect::<Vec<_>>();
  if !extra.is_empty() {
    parts.push(format!("only at dst: {}", path_list_repr(extra)));
  }
  let mut differing = Vec::new();
  for relative in src_files.intersection(&dst_files) {
    if file_size(&src.join(relative))? != file_size(&dst.join(relative))? {
      differing.push(relative.clone());
    }
  }
  if !differing.is_empty() {
    parts.push(format!("size differs: {}", path_list_repr(differing)));
  }
  Ok(if parts.is_empty() { "file sets equal".to_string() } else { parts.join("; ") })
}

fn copy2(src: &Path, dst: &Path) -> anyhow::Result<()> {
  fs::copy(src, dst).with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
  let modified = fs::metadata(src)?.modified()?;
  File::open(dst)?.set_times(FileTimes::new().set_modified(modified))?;
  Ok(())
}

fn move_sidecar(src: &Path, dst: &Path) -> anyhow::Result<Option<(usize, usize, u64)>> {
  if !src.is_dir() {
    return Ok(None);
  }
  let result = (|| -> anyhow::Result<()> {
    for src_file in walk_files(src)? {
      let relative = src_file.strip_prefix(src).expect("walked path is under source sidecar");
      let dst_file = dst.join(relative);
      fs::create_dir_all(dst_file.parent().expect("sidecar file has parent"))?;
      fsutil::atomic_build_mode(&dst_file, SIBLING_MODE, |temporary| -> anyhow::Result<()> {
        copy2(&src_file, temporary)?;
        if file_size(temporary)? != file_size(&src_file)? {
          return Err(anyhow!(
            "transcript sidecar copy size mismatch: {} -> {}",
            src_file.display(),
            dst_file.display()
          ));
        }
        Ok(())
      })?;
    }
    Ok(())
  })();
  if let Err(error) = result {
    let detail = sidecar_file_diff(src, dst)?;
    return Err(anyhow!(
      "transcript sidecar file-set mismatch: {} -> {} ({}); last error: {}",
      src.display(),
      dst.display(),
      detail,
      error
    ));
  }
  let src_files = sidecar_files(src)?;
  let dst_files = sidecar_files(dst)?;
  let bytes = src_files
    .iter()
    .try_fold(0_u64, |sum, relative| file_size(&dst.join(relative)).map(|size| sum + size))?;
  Ok(Some((src_files.len(), dst_files.difference(&src_files).count(), bytes)))
}

pub fn move_transcript(
  session_id: &str,
  src_dir: &Path,
  dst_dir: &Path,
) -> anyhow::Result<PathBuf> {
  let Some(src) = transcript_path(src_dir, session_id)? else {
    return Err(anyhow!(
      "no transcript {session_id}.jsonl under {}",
      expand_account_path(&src_dir.to_string_lossy())?
        .join(login_dirs::PROJECTS_DIR_NAME)
        .display()
    ));
  };
  let dst = expand_account_path(&dst_dir.to_string_lossy())?
    .join(login_dirs::PROJECTS_DIR_NAME)
    .join(
      src
        .parent()
        .expect("transcript has a project directory")
        .file_name()
        .expect("project directory has a name"),
    )
    .join(src.file_name().expect("transcript has a filename"));
  fs::create_dir_all(dst.parent().expect("transcript has parent"))?;
  if dst_holds_newer_transcript(&src, &dst)? {
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      cc_session_id = session_id,
      src = %src.display(),
      dst = %dst.display(),
      src_mtime_ns = file_mtime_ns(&src)?,
      src_size = file_size(&src)?,
      dst_mtime_ns = file_mtime_ns(&dst)?,
      dst_size = file_size(&dst)?,
      "master_cc_transcript_move_stale_refused"
    );
    return Err(anyhow!("{GUARD_REFUSAL_MARKER}: {}", refusal_detail(&src, &dst)?));
  }
  fsutil::atomic_build_mode(&dst, SIBLING_MODE, |temporary| -> anyhow::Result<()> {
    copy2(&src, temporary)?;
    if file_size(temporary)? != file_size(&src)? {
      return Err(anyhow!("transcript copy size mismatch: {} -> {}", src.display(), dst.display()));
    }
    Ok(())
  })?;
  let sidecar_report = move_sidecar(&src.with_extension(""), &dst.with_extension(""))?;
  tracing::info!(
    target: AGENTS_LOG_TARGET,
    cc_session_id = session_id,
    src = %src.display(),
    dst = %dst.display(),
    sidecar_src_files = sidecar_report.map(|report| report.0),
    sidecar_dst_only_files = sidecar_report.map(|report| report.1),
    sidecar_bytes = sidecar_report.map(|report| report.2),
    "claude_account_transcript_moved"
  );
  Ok(dst)
}

/// Runs transcript file work on the blocking pool, so a large transcript does not hold an async worker thread.
pub(super) async fn on_blocking_pool<T: Send + 'static>(
  work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
  tokio::task::spawn_blocking(work).await.context("the Claude transcript task failed")?
}

pub fn newest_transcript_copy(
  cfg: &CharlieBotConfig,
  session_id: &str,
) -> anyhow::Result<Option<(ClaudeAccount, PathBuf)>> {
  let mut best: Option<(i128, PathBuf, ClaudeAccount)> = None;
  for account in pool(cfg)? {
    for path in transcript_matches(Path::new(&account.config_dir), session_id)? {
      let candidate = (file_mtime_ns(&path)?, path, account.clone());
      if best.as_ref().is_none_or(|current| (candidate.0, &candidate.1) > (current.0, &current.1)) {
        best = Some(candidate);
      }
    }
  }
  Ok(best.map(|(_, path, account)| (account, path)))
}

fn tail_window(path: &Path) -> anyhow::Result<String> {
  use std::io::{Read, Seek, SeekFrom};

  let mut file =
    File::open(path).with_context(|| format!("opening transcript {}", path.display()))?;
  let end = file.seek(SeekFrom::End(0))?;
  file.seek(SeekFrom::Start(end.saturating_sub(PROBE_TAIL_BYTES)))?;
  let mut bytes = Vec::new();
  file.read_to_end(&mut bytes)?;
  Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn transcript_tail_line(path: &Path) -> anyhow::Result<Option<String>> {
  Ok(tail_window(path)?.lines().rfind(|line| !line.trim().is_empty()).map(str::to_string))
}

pub fn transcript_lineage_split(label_copy: &Path, newest_copy: &Path) -> anyhow::Result<bool> {
  let Some(tail) = transcript_tail_line(label_copy)? else {
    return Ok(false);
  };
  Ok(!tail_window(newest_copy)?.contains(&tail))
}

pub fn retire_transcript_copies(
  cfg: &CharlieBotConfig,
  session_id: &str,
  keep: usize,
) -> anyhow::Result<()> {
  let mut copies = Vec::new();
  for account in pool(cfg)? {
    for path in transcript_matches(Path::new(&account.config_dir), session_id)? {
      copies.push((file_mtime_ns(&path)?, path));
    }
  }
  copies.sort_by_key(|copy| Reverse(copy.0));
  let excess_copies = copies.into_iter().skip(keep);
  for (_, path) in excess_copies {
    let result = (|| -> anyhow::Result<()> {
      fs::remove_file(&path)?;
      let sidecar = path.with_extension("");
      if sidecar.is_dir() {
        fs::remove_dir_all(&sidecar)?;
      }
      Ok(())
    })();
    if let Err(error) = result {
      tracing::warn!(target: AGENTS_LOG_TARGET, path = %path.display(), error = %error, "claude_account_transcript_retire_failed");
      continue;
    }
    tracing::info!(target: AGENTS_LOG_TARGET, cc_session_id = session_id, path = %path.display(), "claude_account_transcript_retired");
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use charliebot_services::usage::WEEKLY_WINDOW_MINUTES;
  use std::time::Duration as StdDuration;

  use serde_json::json;

  use super::*;

  fn timestamp(value: &str) -> UtcDateTime {
    UtcDateTime::parse(value).unwrap()
  }

  #[test]
  fn only_a_spent_whole_login_window_locks_every_model_and_a_model_rejection_locks_its_family() {
    let sonnet = Some("claude-sonnet-5-5");
    let rejected = |windows: Value| json!({"status": RATE_LIMIT_STATUS_REJECTED, "rateLimitType": "seven_day", "unifiedWindows": windows});
    let whole = rejected(json!({"seven_day": {"utilization": 1.0}}));
    assert_eq!(rejection_of(&whole, sonnet).unwrap().scope, ALL_MODELS);
    let opus_window =
      rejected(json!({"seven_day": {"utilization": 0.4}, "opus_daily": {"utilization": 1.0}}));
    assert_eq!(
      rejection_of(&opus_window, sonnet).unwrap().scope,
      "sonnet",
      "a model's own window holds its family"
    );
    let bare_absent = json!({"status": RATE_LIMIT_STATUS_REJECTED, "rateLimitType": "seven_day"});
    assert_eq!(
      rejection_of(&bare_absent, sonnet).unwrap().scope,
      ALL_MODELS,
      "an absent window list reads the type"
    );
    let other = json!({"status": RATE_LIMIT_STATUS_REJECTED, "rateLimitType": "opus_daily"});
    assert_eq!(rejection_of(&other, sonnet).unwrap().scope, "sonnet");
    assert!(rejection_of(&json!({"status": "allowed"}), sonnet).is_none());
  }

  #[test]
  fn a_rejection_that_runs_on_overage_is_marked_and_a_plain_rejection_is_not() {
    let sonnet = Some("claude-sonnet-5-5");
    let on_overage = json!({"status": RATE_LIMIT_STATUS_REJECTED, "rateLimitType": "five_hour", "isUsingOverage": true});
    assert!(rejection_of(&on_overage, sonnet).unwrap().overage);
    let plain = json!({"status": RATE_LIMIT_STATUS_REJECTED, "rateLimitType": "five_hour", "isUsingOverage": false});
    assert!(!rejection_of(&plain, sonnet).unwrap().overage);
    let unstated = json!({"status": RATE_LIMIT_STATUS_REJECTED, "rateLimitType": "five_hour"});
    assert!(!rejection_of(&unstated, sonnet).unwrap().overage);
  }

  fn window(utilization: f64) -> Value {
    json!({"unifiedWindows":{"five_hour":{"utilization":utilization}}})
  }

  #[test]
  fn scoped_panel_usage_is_not_hidden_by_a_newer_rate_event() {
    let state = ClaudeAccountState::new();
    let now = timestamp("2025-01-01T12:00:00Z");
    observe_usage_panel(
      &state,
      "a",
      &json!({
        "fetched_at":"2025-01-01T11:59:00Z",
        "windows":[{"utilization":85.0,"scope_label":"Fable weekly","window_minutes":10080}]
      }),
    );
    observe_rate_limit(&state, "a", &window(0.20), Some(now));
    assert_eq!(
      latest_reading(&state, "a", Some("claude-fable-5-1"), Some(now)).unwrap().utilization,
      0.85
    );
    assert_eq!(
      latest_reading(&state, "a", Some("claude-opus-4-8"), Some(now)).unwrap().utilization,
      0.20
    );
  }

  #[test]
  fn scoped_panel_usage_is_kept_when_no_general_reading_exists() {
    let state = ClaudeAccountState::new();
    let now = timestamp("2025-01-01T12:00:00Z");
    observe_usage_panel(
      &state,
      "a",
      &json!({
        "fetched_at":"2025-01-01T12:00:00Z",
        "windows":[{
          "utilization":45.0,
          "scope_label":"Fable five-hour",
          "window_minutes":FIVE_HOUR_WINDOW_MINUTES,
          "resets_at":"2025-01-01T17:00:00Z"
        }]
      }),
    );

    let reading = latest_reading(&state, "a", Some("claude-fable-5-1"), Some(now))
      .expect("the scoped panel reading exists without a general reading");

    assert_eq!(reading.at, now);
    assert_eq!(reading.utilization, 0.45);
    assert_eq!(reading.five_hour, Some(0.45));
    // A caller that asks for the general reading gets none: the panel holds only the model's window.
    assert_eq!(latest_reading(&state, "a", None, Some(now)), None);
  }

  #[test]
  fn a_general_panel_window_reads_for_a_model_with_no_scoped_window() {
    let state = ClaudeAccountState::new();
    let now = timestamp("2025-01-01T12:00:00Z");
    observe_usage_panel(
      &state,
      "a",
      &json!({
        "fetched_at":"2025-01-01T12:00:00Z",
        "windows":[{
          "utilization":45.0,
          "window_minutes":FIVE_HOUR_WINDOW_MINUTES,
          "resets_at":"2025-01-01T17:00:00Z"
        }]
      }),
    );

    for model in [Some("claude-fable-5-1"), Some("claude-opus-4-8"), None] {
      let reading =
        latest_reading(&state, "a", model, Some(now)).expect("the general panel reading exists");

      assert_eq!(reading.at, now);
      assert_eq!(reading.utilization, 0.45);
      assert_eq!(reading.five_hour, Some(0.45));
    }
  }

  #[test]
  fn a_panel_with_general_and_scoped_windows_merges_both_readings() {
    let state = ClaudeAccountState::new();
    let now = timestamp("2025-01-01T12:00:00Z");
    observe_usage_panel(
      &state,
      "a",
      &json!({
        "fetched_at":"2025-01-01T12:00:00Z",
        "windows":[
          {"utilization":90.0,"window_minutes":WEEKLY_WINDOW_MINUTES,"resets_at":"2025-01-05T12:00:00Z"},
          {"utilization":20.0,"window_minutes":FIVE_HOUR_WINDOW_MINUTES,"resets_at":"2025-01-01T17:00:00Z"},
          {
            "utilization":50.0,
            "scope_label":"Fable five-hour",
            "window_minutes":FIVE_HOUR_WINDOW_MINUTES,
            "resets_at":"2025-01-01T17:00:00Z"
          }
        ]
      }),
    );

    let reading = latest_reading(&state, "a", Some("claude-fable-5-1"), Some(now))
      .expect("both readings exist");

    // The general window carries the larger utilization. The scoped five-hour window carries the larger five-hour.
    assert_eq!(reading.at, now);
    assert_eq!(reading.utilization, 0.90);
    assert_eq!(reading.five_hour, Some(0.50));
  }

  #[test]
  fn a_panel_with_no_window_for_the_model_reads_nothing() {
    let state = ClaudeAccountState::new();
    let now = timestamp("2025-01-01T12:00:00Z");
    assert_eq!(latest_reading(&state, "a", Some("claude-fable-5-1"), Some(now)), None);
    assert_eq!(latest_reading(&state, "a", None, Some(now)), None);

    observe_usage_panel(
      &state,
      "a",
      &json!({
        "fetched_at":"2025-01-01T12:00:00Z",
        "windows":[{
          "utilization":80.0,
          "scope_label":"Opus five-hour",
          "window_minutes":FIVE_HOUR_WINDOW_MINUTES,
          "resets_at":"2025-01-01T17:00:00Z"
        }]
      }),
    );
    assert_eq!(latest_reading(&state, "a", Some("claude-fable-5-1"), Some(now)), None);
    assert_eq!(latest_reading(&state, "a", None, Some(now)), None);
  }

  #[test]
  fn transcript_moves_copy_sidecars_in_both_directions_and_refuse_newer_destinations() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let destination = root.path().join("destination");
    let transcript = source.join("projects").join("cwd").join("session.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, "one transcript row\n").unwrap();
    fs::create_dir_all(transcript.with_extension("").join("tool-results")).unwrap();
    fs::write(transcript.with_extension("").join("tool-results/result.txt"), "synthetic result")
      .unwrap();
    let destination_only = destination.join("projects/cwd/session/tool-results/retained.txt");
    fs::create_dir_all(destination_only.parent().unwrap()).unwrap();
    fs::write(&destination_only, "destination-only").unwrap();

    move_transcript("session", &source, &destination).unwrap();
    assert_eq!(
      fs::read_to_string(destination.join("projects/cwd/session.jsonl")).unwrap(),
      "one transcript row\n"
    );
    assert_eq!(
      fs::read_to_string(destination.join("projects/cwd/session/tool-results/result.txt")).unwrap(),
      "synthetic result"
    );
    assert_eq!(fs::read_to_string(destination_only).unwrap(), "destination-only");
    move_transcript("session", &destination, &source).unwrap();

    let source_file = source.join("projects/cwd/newer.jsonl");
    let destination_file = destination.join("projects/cwd/newer.jsonl");
    fs::write(&source_file, "old").unwrap();
    fs::write(&destination_file, "newer transcript").unwrap();
    let source_time = UNIX_EPOCH + StdDuration::from_secs(1_600_000_000);
    let destination_time = UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
    File::open(&source_file)
      .unwrap()
      .set_times(FileTimes::new().set_modified(source_time))
      .unwrap();
    File::open(&destination_file)
      .unwrap()
      .set_times(FileTimes::new().set_modified(destination_time))
      .unwrap();
    let error = move_transcript("newer", &source, &destination).unwrap_err().to_string();
    assert!(error.starts_with(GUARD_REFUSAL_MARKER));
    assert!(error.contains("mtime 2023-11-14T22:13:20+00:00"));
    assert_eq!(fs::read_to_string(destination_file).unwrap(), "newer transcript");
  }

  #[test]
  fn a_token_short_clause_names_each_login_with_its_expiry() {
    let now = timestamp("2025-01-01T12:00:00Z");
    let seconds = now.into_inner().unix_timestamp();
    let short = vec![
      ShortTokenLogin {
        label: "short_a".to_string(),
        reason: LESS_THAN_ROUND_MINIMUM,
        expires_at: Some(to_utc_datetime(
          OffsetDateTime::from_unix_timestamp(seconds + 1800).unwrap(),
        )),
      },
      ShortTokenLogin {
        label: "short_b".to_string(),
        reason: "expiresAt_missing",
        expires_at: None,
      },
    ];

    let clause = short_token_clause(&short, now);
    assert!(
      clause.contains("short_a") && clause.contains("12:30 UTC"),
      "the expiry of short_a: {clause}"
    );
    assert!(clause.contains("short_b"), "the login without an expiry: {clause}");
  }

  #[test]
  fn the_five_hour_reading_follows_its_observation() {
    let state = ClaudeAccountState::new();
    let now = timestamp("2025-01-01T12:00:00Z");
    observe_rate_limit(
      &state,
      "a",
      &json!({"unifiedWindows":{"five_hour":{"utilization":0.20},"seven_day":{"utilization":0.60}}}),
      Some(now),
    );
    assert_eq!(latest_reading(&state, "a", None, Some(now)).unwrap().five_hour, Some(0.20));

    // A windowless rejection reads no five-hour value.
    let rejected = json!({"unifiedWindows":{},"status":"rejected","resetsAt":4102462800.0});
    observe_rate_limit(&state, "a", &rejected, Some(now));
    assert_eq!(latest_reading(&state, "a", None, Some(now)).unwrap().five_hour, None);

    // The panel's 300-minute window supplies it, and the newest reading wins whole.
    observe_usage_panel(
      &state,
      "a",
      &json!({"fetched_at":"2025-01-01T12:01:00Z","windows":[{"utilization":45.0,"window_minutes":300}]}),
    );
    let reading = latest_reading(&state, "a", None, Some(now)).unwrap();
    assert_eq!(reading.utilization, 0.45);
    assert_eq!(reading.five_hour, Some(0.45));
  }
}
