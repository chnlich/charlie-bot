//! Claude Code's quota accounts for the quota panel.
//!
//! One account reads one login directory's usage from the Anthropic OAuth usage endpoint. The accounts are the default
//! login directory (label `main`) followed by the `accounts.claude` pool. Every derivation reads the live config, and an
//! account whose login directory stays keeps its object, and with it its backoff.
//!
//! Each emitted copy of its entry is annotated at emit time with the live fields and the expired windows; the stored
//! reading is never written.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use backon::{BackoffBuilder, ExponentialBuilder};
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::headers::bearer_value;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::text_repr::is_truthy;
use charliebot_core::timefmt::utc_now_iso;
use charliebot_services::account_usage::ALL_MODELS;
use charliebot_services::usage::{
  CLAUDE_PROVIDER_ID, DEFAULT_ACCOUNT_LABEL, FIVE_HOUR_WINDOW_MINUTES, FetchOutcome,
  PANEL_COOLDOWNS, PANEL_FETCHED_AT, PANEL_LOGIN_REQUIRED, PANEL_PROVIDER, PANEL_RESERVED_PCT,
  PANEL_RESETS_AT, PANEL_SCOPE_LABEL, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOWS,
  QuotaAccount, UNKNOWN_LIMIT_SHAPE_EVENT, WEEKLY_WINDOW_MINUTES, as_utilization,
  mark_expired_windows,
};
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;
use regex::Regex;
use reqwest::header::{AUTHORIZATION, RETRY_AFTER, USER_AGENT};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc2822;
use tokio::process::Command;
use tokio::sync::Notify;

pub use super::claude_accounts::QuotaState;
use super::claude_accounts::{self, ClaudeAccountState};
use super::claude_pool;
use super::login_dirs::{CREDENTIALS_FILE, ClaudeHost};
use super::token_renewal::{CliRenewal, Renewal};
use crate::drivers::claude_code::login_windows::{account_bucket, login_windows};
use crate::drivers::claude_code::usage_outage::UsageOutage;
use crate::shared::quota::{PanelAccount, QuotaRound};
use charliebot_agents::hold_release;
use charliebot_agents::quota_ledger::{CooldownReason, QuotaLedger};
use charliebot_core::accounts::ClaudeAccount;

/// The OAuth usage endpoint.
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

const ANTHROPIC_BETA: &str = "oauth-2025-04-20";
/// The User-Agent when the installed CLI's version cannot be probed.
const USER_AGENT_FALLBACK: &str = "claude-code/2.1.219";
const HTTP_OAUTH_TIMEOUT: Duration = Duration::from_secs(30);
const EXT_USAGE_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The backoff ladder after a failed round: 60 seconds first, doubling, capped at 30 minutes.
const BACKOFF_MIN_DELAY: Duration = Duration::from_secs(60);
const BACKOFF_CAP_SECONDS: f64 = 30.0 * 60.0;
/// A reading older than this is `stale`, unless a refresh refusal explains it.
const STALE_AFTER: time::Duration = time::Duration::minutes(10);

const PROVIDER_LABEL: &str = "Claude";
const NO_DATA: &str = "no data";

/// The plan windows the response names by field: `(camel name, snake name, window length in minutes)`.
const CLAUDE_WINDOW_FIELDS: [(&str, &str, i64); 2] = [
  ("fiveHour", "five_hour", FIVE_HOUR_WINDOW_MINUTES as i64),
  ("sevenDay", "seven_day", WEEKLY_WINDOW_MINUTES),
];
/// The response keys that are not plan windows and carry no shape the panel reads. The extra-usage bill is one.
const IGNORED_USAGE_FIELDS: [&str; 2] = ["extra_usage", "extraUsage"];
/// The window length of each `limits[].group` the response reports. Any other group is skipped with a warning.
const LIMIT_GROUP_WINDOW_MINUTES: [(&str, i64); 2] =
  [("session", FIVE_HOUR_WINDOW_MINUTES as i64), ("weekly", WEEKLY_WINDOW_MINUTES)];

static CLI_VERSION: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\d+\.\d+\.\d+").expect("the version pattern is valid"));

/// The HTTP client and the usage endpoint the quota accounts call, and the CLI that renews a login's token. Production
/// builds it from the environment and the URL constant. Tests point the endpoint at a local server and name a stub CLI.
pub struct QuotaHttp {
  client: Client,
  usage_url: String,
  renewal: CliRenewal,
  outage: UsageOutage,
}

impl QuotaHttp {
  /// The production client: the shared outbound client, configured from the process environment.
  pub fn from_process() -> anyhow::Result<Self> {
    let client = http_client::client(&Settings::from_env())?;
    Ok(Self::new(client, USAGE_URL, CliRenewal::default()))
  }

  pub fn new(client: Client, usage_url: &str, renewal: CliRenewal) -> Self {
    Self { client, usage_url: usage_url.to_string(), renewal, outage: UsageOutage::default() }
  }
}

/// What one account carries between rounds: why its last fetch returned nothing, its backoff, and the refresh refusal
/// that its last token renewal met, if the refusal still holds.
struct Round {
  last_error: String,
  backoff_seconds: f64,
  backoff_until: f64,
  refresh_failure: Option<String>,
}

impl Default for Round {
  fn default() -> Self {
    Self {
      last_error: NO_DATA.to_string(),
      backoff_seconds: 0.0,
      backoff_until: 0.0,
      refresh_failure: None,
    }
  }
}

/// The Claude quota accounts, kept between rounds by login directory.
pub struct QuotaAccounts {
  state: Arc<ClaudeAccountState>,
  http: Arc<QuotaHttp>,
  by_dir: Mutex<HashMap<PathBuf, Arc<PanelAccount<ClaudeQuotaAccount>>>>,
}

impl QuotaAccounts {
  pub fn new(state: Arc<ClaudeAccountState>, http: Arc<QuotaHttp>) -> Self {
    Self { state, http, by_dir: Mutex::new(HashMap::new()) }
  }

  /// A read of pool login `label`'s usage now, or `None` when the panel has no account for the login.
  pub(crate) fn read_now(
    &self,
    host: &ClaudeHost,
    cfg: &CharlieBotConfig,
    label: &str,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    let entry = cfg.accounts.claude.iter().find(|account| account.label == label)?;
    let dir =
      abspath(&host.expand(&entry.config_dir)).and_then(|dir| self.derive(host, cfg).map(|_| dir));
    let account = dir.map(|dir| {
      self
        .by_dir
        .lock()
        .expect("the Claude quota accounts are not poisoned")
        .get(&dir)
        .map(Arc::clone)
    });
    let label = label.to_string();
    Some(Box::pin(async move {
      let account = account?.with_context(|| format!("login {label:?} has no usage account"))?;
      account.0.read_on_demand(&label).await
    }))
  }

  /// The Claude logins in panel order, the default login first and then the pool. A login whose directory stays in
  /// the config keeps its account object, and a login the config dropped is forgotten. `quota_accounts` returns this
  /// list.
  pub fn derive(
    &self,
    host: &ClaudeHost,
    cfg: &CharlieBotConfig,
  ) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let ledger = Arc::new(QuotaLedger::open(&cfg.charliebot_home));
    let pool: Vec<(String, String)> = cfg
      .accounts
      .claude
      .iter()
      .map(|account| (account.label.clone(), account.config_dir.clone()))
      .collect();
    let mut pool_dirs = HashMap::new();
    for (label, raw) in &pool {
      pool_dirs.insert(label.clone(), abspath(&host.expand(raw))?.to_string_lossy().into_owned());
    }
    let logins = derive_login_dirs(host, &pool)?;

    let mut by_dir = self.by_dir.lock().expect("the Claude quota accounts are not poisoned");
    let mut accounts: Vec<Arc<dyn QuotaAccount>> = Vec::new();
    let mut live = HashSet::new();
    for (label, dir) in logins {
      let account = match by_dir.get(&dir) {
        Some(existing) if existing.0.label == label => Arc::clone(existing),
        Some(existing) => Arc::new(PanelAccount(existing.0.relabeled(&label))),
        None => Arc::new(PanelAccount(ClaudeQuotaAccount::new(
          &label,
          dir.join(CREDENTIALS_FILE),
          Arc::clone(&self.state),
          Arc::clone(&ledger),
          Arc::clone(&self.http),
        ))),
      };
      account.0.set_login_dir(pool_dirs.get(&label).cloned());
      accounts.push(Arc::clone(&account) as Arc<dyn QuotaAccount>);
      by_dir.insert(dir.clone(), account);
      live.insert(dir);
    }
    by_dir.retain(|dir, _| live.contains(dir));
    Ok(accounts)
  }
}

/// One Claude login on the quota panel: its label, its credentials file, and the state it carries between rounds.
pub struct ClaudeQuotaAccount {
  label: String,
  credentials_path: PathBuf,
  /// The login directory of a pool entry, or `None` for an account that is not one. Only a pool entry carries the
  /// `login_required` mark.
  login_dir: Mutex<Option<String>>,
  state: Arc<ClaudeAccountState>,
  ledger: Arc<QuotaLedger>,
  http: Arc<QuotaHttp>,
  round: Arc<Mutex<Round>>,
}

impl ClaudeQuotaAccount {
  pub fn new(
    label: &str,
    credentials_path: PathBuf,
    state: Arc<ClaudeAccountState>,
    ledger: Arc<QuotaLedger>,
    http: Arc<QuotaHttp>,
  ) -> Self {
    Self {
      label: label.to_string(),
      credentials_path,
      login_dir: Mutex::new(None),
      state,
      ledger,
      http,
      round: Arc::new(Mutex::new(Round::default())),
    }
  }

  /// The same login under another label. The backoff and the last error carry over.
  fn relabeled(&self, label: &str) -> Self {
    Self {
      label: label.to_string(),
      credentials_path: self.credentials_path.clone(),
      login_dir: Mutex::new(None),
      state: Arc::clone(&self.state),
      ledger: Arc::clone(&self.ledger),
      http: Arc::clone(&self.http),
      round: Arc::clone(&self.round),
    }
  }

  fn set_login_dir(&self, login_dir: Option<String>) {
    *self.login_dir.lock().expect("the login directory is not poisoned") = login_dir;
  }

  fn login_dir(&self) -> Option<String> {
    self.login_dir.lock().expect("the login directory is not poisoned").clone()
  }

  fn set_error(&self, message: &str) {
    self.round.lock().expect("the account round is not poisoned").last_error = message.to_string();
  }

  fn in_backoff(&self) -> bool {
    now_seconds() < self.round.lock().expect("the account round is not poisoned").backoff_until
  }

  fn backoff_seconds(&self) -> f64 {
    self.round.lock().expect("the account round is not poisoned").backoff_seconds
  }

  /// Advances the backoff ladder and starts the new backoff now. The backoff lasts at least `floor`, the wait that the
  /// server's `Retry-After` names.
  fn arm_backoff(&self, floor: Option<Duration>) {
    let mut round = self.round.lock().expect("the account round is not poisoned");
    round.backoff_seconds = next_backoff_seconds(round.backoff_seconds);
    let floor = floor.map_or(0.0, |floor| floor.as_secs_f64());
    round.backoff_until = now_seconds() + round.backoff_seconds.max(floor);
  }

  fn clear_backoff(&self) {
    self.round.lock().expect("the account round is not poisoned").backoff_seconds = 0.0;
  }

  fn set_refresh_failure(&self, reason: Option<String>) {
    self.round.lock().expect("the account round is not poisoned").refresh_failure = reason;
  }

  /// One round. The usage is fetched. A 401 renews the token once and retries once. A second 401, a 429 or a 5xx backs
  /// off.
  async fn read_round(&self) -> anyhow::Result<Option<Map<String, Value>>> {
    if self.in_backoff() {
      return Ok(None);
    }
    let Some(credentials) = read_credentials(&self.state.quota, &self.credentials_path)? else {
      self.set_error("credentials not found");
      return Ok(None);
    };
    let (mut response, mut opened) = self.get_usage(&credentials.access_token).await?;
    if response.status() == StatusCode::UNAUTHORIZED {
      let Some(access_token) = self.reauthenticate(&credentials.access_token).await? else {
        self.arm_backoff(None);
        return Ok(None);
      };
      (response, opened) = self.get_usage(&access_token).await?;
      if response.status() == StatusCode::UNAUTHORIZED {
        self.set_error("auth rejected");
        self.arm_backoff(None);
        tracing::warn!(
          target: AGENTS_LOG_TARGET,
          account = %self.label,
          backoff_seconds = self.backoff_seconds(),
          "ext_usage_auth_rejected_after_renewal"
        );
        return Ok(None);
      }
    }
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
      self.set_error("rate limited");
      let header = response.headers().get(RETRY_AFTER).and_then(|value| value.to_str().ok());
      self.arm_backoff(retry_after(header, OffsetDateTime::now_utc()));
      tracing::warn!(
        target: AGENTS_LOG_TARGET,
        account = %self.label,
        backoff_seconds = self.backoff_seconds(),
        "ext_usage_rate_limited"
      );
      return Ok(None);
    }
    if response.status().is_server_error() {
      return self.server_error(response, opened);
    }
    self.clear_backoff();
    self.set_refresh_failure(None);
    let response = raise_for_status(response)?;
    let raw: Value = response.json().await.context("the usage response is not JSON")?;
    let usage = transform_response(&raw, &self.label, &self.state.quota)?;
    // The account pool ranks logins by their newest reading, and the panel poll is that reading's source.
    claude_accounts::observe_usage_panel(&self.state, &self.label, &Value::Object(usage.clone()));
    Ok(Some(usage))
  }

  /// One usage request outside the panel's round, stored for pool login `label`. It renews no token and writes no
  /// panel error: the panel's next round does both.
  async fn read_on_demand(&self, label: &str) -> anyhow::Result<()> {
    if self.in_backoff() {
      bail!("the usage requests of the login are backing off");
    }
    let Some(credentials) = read_credentials(&self.state.quota, &self.credentials_path)? else {
      bail!("credentials not found");
    };
    let (response, _) = self.get_usage(&credentials.access_token).await?;
    if response.status() == StatusCode::TOO_MANY_REQUESTS || response.status().is_server_error() {
      let header = response.headers().get(RETRY_AFTER).and_then(|value| value.to_str().ok());
      self.arm_backoff(retry_after(header, OffsetDateTime::now_utc()));
    }
    let raw: Value =
      raise_for_status(response)?.json().await.context("the usage response is not JSON")?;
    let usage = transform_response(&raw, label, &self.state.quota)?;
    claude_accounts::observe_usage_panel(&self.state, label, &Value::Object(usage));
    Ok(())
  }

  /// One usage answer, and whether it is the first 5xx of an outage (see [`UsageOutage::record`]).
  async fn get_usage(&self, access_token: &str) -> anyhow::Result<(Response, bool)> {
    let user_agent = user_agent(&self.state.quota).await;
    let response = self
      .http
      .client
      .get(&self.http.usage_url)
      .header(AUTHORIZATION, bearer_value(access_token))
      .header("anthropic-beta", ANTHROPIC_BETA)
      .header(USER_AGENT, user_agent)
      .timeout(HTTP_OAUTH_TIMEOUT)
      .send()
      .await
      .with_context(|| format!("requesting the usage of {}", self.label))?;
    let opened = self.http.outage.record(response.status());
    Ok((response, opened))
  }

  /// A 5xx is transient: the account backs off on the 429 ladder and shows the status as its last error, and it keeps
  /// its last reading. Only the outage's first 5xx returns the error, which the poller logs once.
  fn server_error(
    &self,
    response: Response,
    opens: bool,
  ) -> anyhow::Result<Option<Map<String, Value>>> {
    let status = response.status();
    let error = raise_for_status(response).expect_err("a 5xx status is always an error");
    self.set_error(&format!("usage endpoint {}", status.as_u16()));
    self.arm_backoff(None);
    if opens { Err(error) } else { Ok(None) }
  }

  /// A usable access token after a 401. The Claude CLI renews the login's token, because its refresh rotates the refresh
  /// token in the credentials file that the CLI owns. A token that another process already renewed is used before any
  /// renewal. A login that a live keyed round uses is not renewed: the renewal revokes
  /// that round's token.
  async fn reauthenticate(&self, failed_token: &str) -> anyhow::Result<Option<String>> {
    let Some(credentials) = read_credentials(&self.state.quota, &self.credentials_path)? else {
      self.set_error("credentials not found");
      return Ok(None);
    };
    if credentials.access_token != failed_token {
      self.set_refresh_failure(None);
      return Ok(Some(credentials.access_token));
    }
    let in_use = match self.state.reservations() {
      Some(reservations) => claude_pool::keyed_logins_in_use(reservations)?.contains(&self.label),
      None => false,
    };
    if in_use {
      tracing::info!(
        target: AGENTS_LOG_TARGET,
        account = %self.label,
        "ext_usage_token_renewal_held_by_live_round"
      );
      self.set_error("login in use by a running round");
      return Ok(None);
    }
    let http = Arc::clone(&self.http);
    let path = self.credentials_path.clone();
    let renewal =
      tokio::task::spawn_blocking(move || http.renewal.renew(&path, UtcDateTime::now()))
        .await
        .context("the token renewal task failed")?;
    match renewal {
      Renewal::Renewed(access_token) => {
        self.set_refresh_failure(None);
        Ok(Some(access_token))
      }
      Renewal::Refused(reason) => {
        tracing::warn!(
          target: AGENTS_LOG_TARGET,
          account = %self.label,
          cause = %reason,
          "ext_usage_token_renewal_failed"
        );
        self.set_refresh_failure(Some("login renewal failed".to_string()));
        self.set_error("token refresh failed");
        Ok(None)
      }
    }
  }

  /// The cooldowns of this login that a quota error holds, as `{scope, until}` in key order. A hold that a newer reading
  /// lifts is left out, as the selection leaves it. Auth, access and endpoint
  /// holds are left out: the login-required mark and the stale reason report those.
  fn cooldowns(&self, now: UtcDateTime) -> anyhow::Result<Vec<Value>> {
    let mut cooldowns = Vec::new();
    for (key, hold) in self.ledger.active_for_account(CLAUDE_PROVIDER_ID, &self.label, now)? {
      let QuotaBucketKey::Account { scope, .. } = key else { continue };
      if hold.reason != CooldownReason::QuotaError {
        continue;
      }
      let family = if scope == ALL_MODELS { "" } else { scope.as_str() };
      let observed = login_windows(&self.state, &self.label, family, now)?;
      if !hold_release::lifts(&hold, &observed.windows, observed.sampled_at) {
        cooldowns.push(json!({"scope": scope, "until": hold.out_until.to_str()}));
      }
    }
    Ok(cooldowns)
  }

  /// Whether the login needs a login: its credentials are absent, or an all-models hold in the ledger records a refused
  /// authentication. A quota, access, timeout or iteration hold does not count.
  fn login_required(&self, login_dir: &str, now: UtcDateTime) -> anyhow::Result<bool> {
    let account = ClaudeAccount { label: self.label.clone(), config_dir: login_dir.to_string() };
    let auth_refused = self
      .ledger
      .active(&account_bucket(&self.label, ALL_MODELS), now)?
      .is_some_and(|hold| hold.reason == CooldownReason::AuthRefused);
    Ok(auth_refused || !claude_accounts::credentials_present(&account))
  }

  /// The live windows that a rate-limit event reports newer than the panel's reading. Each matching window takes the
  /// event's utilization and reset, and the entry's sample time becomes the event's time. Works on the caller's copy.
  fn overlay_live_windows(&self, entry: &mut Map<String, Value>) {
    let Some(event) = claude_accounts::event_reading(&self.state, &self.label) else {
      return;
    };
    let fetched = entry
      .get(PANEL_FETCHED_AT)
      .and_then(Value::as_str)
      .and_then(|text| UtcDateTime::parse(text).ok());
    if fetched.is_some_and(|fetched| event.at <= fetched) {
      return;
    }
    let Some(Value::Array(windows)) = entry.get_mut(PANEL_WINDOWS) else {
      return;
    };
    let mut overlaid = false;
    for window in windows.iter_mut().filter_map(Value::as_object_mut) {
      let minutes = window.get(PANEL_WINDOW_MINUTES).and_then(Value::as_i64);
      let scope = window
        .get(PANEL_SCOPE_LABEL)
        .and_then(Value::as_str)
        .map_or_else(|| ALL_MODELS.to_string(), str::to_lowercase);
      let live = event.windows.iter().find(|live| {
        live.window_minutes.map(i64::from) == minutes && live.scope.to_lowercase() == scope
      });
      let Some(live) = live else {
        continue;
      };
      window.insert(PANEL_UTILIZATION.to_string(), json!(live.utilization * 100.0));
      window.insert(
        PANEL_RESETS_AT.to_string(),
        json!(live.resets_at.map_or_else(String::new, UtcDateTime::to_str)),
      );
      overlaid = true;
    }
    if overlaid {
      entry.insert(PANEL_FETCHED_AT.to_string(), json!(event.at.to_str()));
    }
  }

  /// The reason the entry's reading is stale. A reading kept while a refresh is refused carries that refusal's reason,
  /// whatever its age. Otherwise a reading older than [`STALE_AFTER`] is `stale`.
  fn stale_reason(&self, entry: &Map<String, Value>, now: UtcDateTime) -> Option<String> {
    if entry.contains_key(PANEL_WINDOWS)
      && let Some(reason) =
        self.round.lock().expect("the account round is not poisoned").refresh_failure.clone()
    {
      return Some(reason);
    }
    let fetched = entry
      .get(PANEL_FETCHED_AT)
      .and_then(Value::as_str)
      .and_then(|text| UtcDateTime::parse(text).ok())?;
    (now.into_inner() - fetched.into_inner() > STALE_AFTER).then(|| "stale".to_string())
  }
}

impl QuotaRound for ClaudeQuotaAccount {
  const PROVIDER: &'static str = CLAUDE_PROVIDER_ID;
  const PROVIDER_LABEL: &'static str = PROVIDER_LABEL;

  fn label(&self) -> &str {
    &self.label
  }

  fn last_error(&self) -> String {
    self.round.lock().expect("the account round is not poisoned").last_error.clone()
  }

  fn fetch_round(&self) -> BoxFuture<'_, anyhow::Result<Option<Map<String, Value>>>> {
    Box::pin(self.read_round())
  }

  /// A backing-off login is skipped: its read would return nothing and its round waits no pace gap.
  fn fetch_outcome(&self) -> BoxFuture<'_, anyhow::Result<FetchOutcome>> {
    Box::pin(async move {
      if self.in_backoff() {
        return Ok(FetchOutcome::Skipped);
      }
      Ok(self.read_round().await?.map_or(FetchOutcome::Failed, FetchOutcome::Reading))
    })
  }

  fn change_notifier(&self) -> Option<Arc<Notify>> {
    Some(Arc::clone(&self.state.changed))
  }

  /// Annotates one emitted copy of the entry at `now`. The order matters: the live streamed windows overlay the reading
  /// first, so the expiry marks judge the windows that the panel will show.
  fn annotate(&self, entry: &mut Map<String, Value>, now: UtcDateTime) -> anyhow::Result<()> {
    self.overlay_live_windows(entry);
    let sampled = entry
      .get(PANEL_FETCHED_AT)
      .and_then(Value::as_str)
      .and_then(|text| UtcDateTime::parse(text).ok());
    *entry = mark_expired_windows(entry, sampled, now);
    let cooldowns = self.cooldowns(now)?;
    if !cooldowns.is_empty() {
      entry.insert(PANEL_COOLDOWNS.to_string(), Value::Array(cooldowns));
    }
    if let Some(login_dir) = self.login_dir()
      && self.login_required(&login_dir, now)?
    {
      entry.insert(PANEL_LOGIN_REQUIRED.to_string(), Value::String(login_dir));
    }
    let reserved = self
      .state
      .reservations()
      .map_or(0, |table| table.reserved_count(&account_bucket(&self.label, ALL_MODELS), now));
    if reserved > 0 {
      // Each run that holds headroom reserves 5% of the login's five-hour window.
      entry.insert(PANEL_RESERVED_PCT.to_string(), json!(reserved * 5));
    }
    if let Some(reason) = self.stale_reason(entry, now) {
      entry.insert("stale_reason".to_string(), json!(reason));
    }
    Ok(())
  }
}

/// The logins the quota panel lists: the default login directory under label `main`, then the pool entries under
/// their labels. An entry that names a directory already listed is skipped, and a label already taken is logged and
/// skipped.
fn derive_login_dirs(
  host: &ClaudeHost,
  pool: &[(String, String)],
) -> anyhow::Result<Vec<(String, PathBuf)>> {
  let default = abspath(&host.default_dir())?;
  let mut seen = HashSet::from([default.clone()]);
  let mut labels = HashSet::from([DEFAULT_ACCOUNT_LABEL.to_string()]);
  let mut logins = vec![(DEFAULT_ACCOUNT_LABEL.to_string(), default)];
  for (label, raw) in pool {
    let expanded = abspath(&host.expand(raw))?;
    if seen.contains(&expanded) {
      continue;
    }
    if labels.contains(label) {
      tracing::error!(
        target: AGENTS_LOG_TARGET,
        provider = CLAUDE_PROVIDER_ID,
        dir = %expanded.display(),
        label = label.as_str(),
        "ext_usage_account_label_collision_skip"
      );
      continue;
    }
    seen.insert(expanded.clone());
    labels.insert(label.clone());
    logins.push((label.clone(), expanded));
  }
  Ok(logins)
}

/// The path made absolute: joined to the working directory when it is relative, with `.` and `..` resolved
/// lexically.
fn abspath(path: &Path) -> anyhow::Result<PathBuf> {
  let joined = if path.is_absolute() {
    path.to_path_buf()
  } else {
    std::env::current_dir().context("reading the working directory")?.join(path)
  };
  let mut normal = PathBuf::new();
  for component in joined.components() {
    match component {
      Component::ParentDir => {
        normal.pop();
      }
      Component::CurDir => {}
      other => normal.push(other.as_os_str()),
    }
  }
  Ok(normal)
}

/// The access token of a credentials file.
struct Credentials {
  access_token: String,
}

/// The wait a `Retry-After` header names: delta-seconds, or an HTTP date in its RFC 2822 form, which a date already past
/// makes zero. `None` when the header is absent or names neither form.
fn retry_after(value: Option<&str>, now: OffsetDateTime) -> Option<Duration> {
  let value = value?.trim();
  if let Ok(seconds) = value.parse::<u64>() {
    return Some(Duration::from_secs(seconds));
  }
  let moment = OffsetDateTime::parse(value, &Rfc2822).ok()?;
  Some(Duration::try_from(moment - now).unwrap_or_default())
}

/// The tokens in a credentials file, or `None` after a logged warning when the file is missing or holds no access
/// token. A file that is not JSON, or whose `claudeAiOauth` is not an object, fails the round.
fn read_credentials(quota: &QuotaState, path: &Path) -> anyhow::Result<Option<Credentials>> {
  if !path.exists() {
    warn_credentials_once(quota, "ext_usage_credentials_not_found", path);
    return Ok(None);
  }
  let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
  let data: Value =
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
  let data =
    data.as_object().with_context(|| format!("{} is not a JSON object", path.display()))?;
  let no_oauth = Map::new();
  let oauth = match data.get("claudeAiOauth") {
    None => &no_oauth,
    Some(value) => value
      .as_object()
      .with_context(|| format!("{}: claudeAiOauth is not an object", path.display()))?,
  };
  let access_token = match oauth.get("accessToken") {
    Some(value) if is_truthy(value) => value
      .as_str()
      .with_context(|| format!("{}: accessToken is not a string", path.display()))?
      .to_string(),
    Some(_) | None => {
      warn_credentials_once(quota, "ext_usage_no_access_token", path);
      return Ok(None);
    }
  };
  // expiresAt is not read here. A keyed placement reads it in claude_accounts and renews a short login before it starts.
  quota
    .warned
    .lock()
    .expect("the warnings are not poisoned")
    .credentials
    .retain(|(_, known)| known != path);
  Ok(Some(Credentials { access_token }))
}

/// The error for a non-success status: its class, the code and reason, the URL, and the MDN page for the code.
fn raise_for_status(response: Response) -> anyhow::Result<Response> {
  let status = response.status();
  let category = match status.as_u16() {
    200..=299 => return Ok(response),
    100..=199 => "Informational response",
    300..=399 => "Redirect response",
    400..=499 => "Client error",
    500..=599 => "Server error",
    _ => "Invalid status code",
  };
  let reason = status.canonical_reason().context("the HTTP status has no canonical reason")?;
  bail!(
    "{category} '{} {}' for url '{}'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{}",
    status.as_u16(),
    reason,
    response.url(),
    status.as_u16()
  );
}

/// Logs one credentials warning per event and path until a read of the path returns a token.
fn warn_credentials_once(quota: &QuotaState, event: &'static str, path: &Path) {
  let fresh = quota
    .warned
    .lock()
    .expect("the warnings are not poisoned")
    .credentials
    .insert((event, path.to_path_buf()));
  if !fresh {
    return;
  }
  match event {
    "ext_usage_credentials_not_found" => {
      tracing::warn!(target: AGENTS_LOG_TARGET, path = %path.display(), "ext_usage_credentials_not_found");
    }
    "ext_usage_no_access_token" => {
      tracing::warn!(target: AGENTS_LOG_TARGET, path = %path.display(), "ext_usage_no_access_token");
    }
    _ => unreachable!("warn_credentials_once has no warning for the event {event:?}"),
  }
}

/// The User-Agent every OAuth request carries: the installed CLI's version. The probe runs on the first request and its
/// answer is cached on the state, so a process pays for the subprocess once.
async fn user_agent(quota: &QuotaState) -> String {
  quota.user_agent.get_or_init(probe_user_agent).await.clone()
}

async fn probe_user_agent() -> String {
  let (user_agent, source) = match probe_cli_version().await {
    Some(version) => (format!("claude-code/{version}"), "probe"),
    None => (USER_AGENT_FALLBACK.to_string(), "fallback"),
  };
  let version = user_agent.strip_prefix("claude-code/").unwrap_or(&user_agent).to_string();
  if source == "fallback" {
    tracing::warn!(target: AGENTS_LOG_TARGET, version = %version, source, "ext_usage_user_agent_resolved");
  } else {
    tracing::info!(target: AGENTS_LOG_TARGET, version = %version, source, "ext_usage_user_agent_resolved");
  }
  user_agent
}

/// One `claude --version` probe. The program is found on PATH and runs without a shell. A missing program, a non-zero
/// exit, a timeout, or output without a version all return `None`.
async fn probe_cli_version() -> Option<String> {
  let child = match Command::new("claude")
    .arg("--version")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
  {
    Ok(child) => child,
    Err(error) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, error = %error, "ext_usage_version_probe_failed");
      return None;
    }
  };
  let output = match tokio::time::timeout(EXT_USAGE_VERSION_PROBE_TIMEOUT, child.wait_with_output())
    .await
  {
    Ok(Ok(output)) => output,
    Ok(Err(error)) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, error = %error, "ext_usage_version_probe_failed");
      return None;
    }
    Err(_) => {
      tracing::debug!(target: AGENTS_LOG_TARGET, "ext_usage_version_probe_timed_out");
      return None;
    }
  };
  if !output.status.success() {
    return None;
  }
  CLI_VERSION
    .find(&String::from_utf8_lossy(&output.stdout))
    .map(|version| version.as_str().to_string())
}

/// The window length of a plan window, or of a scoped one, with the scope label it sorts by (empty for a plan window).
struct Window {
  window_minutes: i64,
  scope_label: String,
  entry: Value,
}

/// The usage the panel stores, built from one response. The plan windows come first in their fixed order, then the
/// scoped windows, all sorted by window length and scope label. A reading timestamp and the provider complete it.
pub fn transform_response(
  raw: &Value,
  account: &str,
  quota: &QuotaState,
) -> anyhow::Result<Map<String, Value>> {
  let raw = raw.as_object().context("the usage response is not a JSON object")?;
  let mut windows = Vec::new();
  for (camel, snake, window_minutes) in CLAUDE_WINDOW_FIELDS {
    windows.push(plan_window(raw, camel, snake, window_minutes)?);
  }
  windows.extend(scoped_windows(raw, account, quota)?);
  windows.sort_by_key(|window| (window.window_minutes, window.scope_label.clone()));

  let known = |key: &str| {
    CLAUDE_WINDOW_FIELDS.iter().any(|(camel, snake, _)| key == *camel || key == *snake)
      || IGNORED_USAGE_FIELDS.contains(&key)
  };
  for (key, value) in raw {
    if !known(key) && value.as_object().is_some_and(|object| object.contains_key("utilization")) {
      warn_limit_shape(quota, account, LimitSlot::Name(key), "unrecognized window field");
    }
  }

  let mut usage = Map::new();
  usage.insert(
    PANEL_WINDOWS.to_string(),
    Value::Array(windows.into_iter().map(|window| window.entry).collect()),
  );
  usage.insert(PANEL_FETCHED_AT.to_string(), json!(utc_now_iso()));
  usage.insert(PANEL_PROVIDER.to_string(), json!(CLAUDE_PROVIDER_ID));
  Ok(usage)
}

/// One plan window, read from the `camel` key, or from `snake` when `camel` is absent. A falsy value reads as an
/// empty object.
fn plan_window(
  raw: &Map<String, Value>,
  camel: &str,
  snake: &str,
  window_minutes: i64,
) -> anyhow::Result<Window> {
  let no_bucket = Map::new();
  let bucket = match raw.get(camel).or_else(|| raw.get(snake)) {
    Some(value) if is_truthy(value) => {
      value.as_object().with_context(|| format!("the {camel} window is not an object"))?
    }
    Some(_) | None => &no_bucket,
  };
  let resets_at = match bucket.get("resetsAt") {
    Some(value) => value.clone(),
    None => bucket.get("resets_at").cloned().unwrap_or_else(|| json!("")),
  };
  let mut entry = Map::new();
  entry.insert(PANEL_WINDOW_MINUTES.to_string(), json!(window_minutes));
  entry.insert(PANEL_UTILIZATION.to_string(), json!(as_utilization(bucket.get("utilization"))));
  entry.insert(PANEL_RESETS_AT.to_string(), resets_at);
  Ok(Window { window_minutes, scope_label: String::new(), entry: Value::Object(entry) })
}

/// The windows of the per-model `limits` entries. An entry without a scope is the plan-wide limit that the top-level
/// fields cover, so it is skipped silently. An entry that cannot be identified is skipped with a warning.
fn scoped_windows(
  raw: &Map<String, Value>,
  account: &str,
  quota: &QuotaState,
) -> anyhow::Result<Vec<Window>> {
  let entries = match raw.get("limits") {
    None | Some(Value::Null) => return Ok(Vec::new()),
    Some(Value::Array(entries)) => entries,
    Some(_) => {
      warn_limit_shape(quota, account, LimitSlot::Name("limits"), "limits is not a list");
      return Ok(Vec::new());
    }
  };
  let mut windows = Vec::new();
  let indexed_entries = entries.iter().enumerate();
  for (index, entry) in indexed_entries {
    let slot = entry
      .as_object()
      .and_then(|object| object.get("kind"))
      .and_then(Value::as_str)
      .map_or(LimitSlot::Index(index), LimitSlot::Name);
    let Some(entry) = entry.as_object() else {
      warn_limit_shape(quota, account, slot, "entry is not an object");
      continue;
    };
    let scope = match entry.get("scope") {
      None | Some(Value::Null) => continue,
      Some(scope) => scope,
    };
    let group = entry.get("group").and_then(Value::as_str);
    let Some(window_minutes) = LIMIT_GROUP_WINDOW_MINUTES
      .iter()
      .find(|(known, _)| Some(*known) == group)
      .map(|(_, minutes)| *minutes)
    else {
      warn_limit_shape(quota, account, slot, "unknown limit group");
      continue;
    };
    let display_name = scope
      .as_object()
      .and_then(|scope| scope.get("model"))
      .and_then(Value::as_object)
      .and_then(|model| model.get("display_name"))
      .and_then(Value::as_str)
      .filter(|name| !name.is_empty());
    let Some(display_name) = display_name else {
      warn_limit_shape(quota, account, slot, "missing model display_name");
      continue;
    };
    let utilization = as_utilization(entry.get("percent"));
    if utilization.is_none() {
      warn_limit_shape(quota, account, slot, "missing percent");
    }
    let resets_at = match entry.get("resets_at") {
      Some(value) if is_truthy(value) => value.clone(),
      Some(_) | None => json!(""),
    };
    let mut scoped = Map::new();
    scoped.insert(PANEL_WINDOW_MINUTES.to_string(), json!(window_minutes));
    scoped.insert(PANEL_SCOPE_LABEL.to_string(), json!(display_name));
    scoped.insert(PANEL_UTILIZATION.to_string(), json!(utilization));
    scoped.insert(PANEL_RESETS_AT.to_string(), resets_at);
    windows.push(Window {
      window_minutes,
      scope_label: display_name.to_string(),
      entry: Value::Object(scoped),
    });
  }
  Ok(windows)
}

/// Logs one unrecognized limit shape the first time the process sees it for an account.
#[derive(Clone, Copy)]
enum LimitSlot<'a> {
  Name(&'a str),
  Index(usize),
}

impl LimitSlot<'_> {
  fn key(self) -> String {
    match self {
      Self::Name(name) => name.to_string(),
      Self::Index(index) => index.to_string(),
    }
  }
}

fn warn_limit_shape(quota: &QuotaState, account: &str, slot: LimitSlot<'_>, reason: &str) {
  let key = (account.to_string(), slot.key(), reason.to_string());
  let fresh = quota.warned.lock().expect("the warnings are not poisoned").limit_shapes.insert(key);
  if fresh {
    match slot {
      LimitSlot::Name(slot) => tracing::warn!(
        target: AGENTS_LOG_TARGET,
        provider = CLAUDE_PROVIDER_ID,
        account = account,
        slot = slot,
        reason = reason,
        "{}",
        UNKNOWN_LIMIT_SHAPE_EVENT
      ),
      LimitSlot::Index(slot) => tracing::warn!(
        target: AGENTS_LOG_TARGET,
        provider = CLAUDE_PROVIDER_ID,
        account = account,
        slot = slot,
        reason = reason,
        "{}",
        UNKNOWN_LIMIT_SHAPE_EVENT
      ),
    }
  }
}

/// The next backoff: the ladder's first delay above `previous`, so 60 seconds first, doubling, capped at 30 minutes.
fn next_backoff_seconds(previous: f64) -> f64 {
  if previous >= BACKOFF_CAP_SECONDS {
    return BACKOFF_CAP_SECONDS;
  }
  ExponentialBuilder::default()
    .with_min_delay(BACKOFF_MIN_DELAY)
    .with_max_delay(Duration::from_secs_f64(BACKOFF_CAP_SECONDS))
    .with_factor(2.0)
    .without_max_times()
    .build()
    .map(|delay| delay.as_secs_f64())
    .find(|delay| *delay > previous)
    .expect("the delay ladder has a step above any earlier delay below its cap")
}

fn now_seconds() -> f64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .expect("the system clock is after the Unix epoch")
    .as_secs_f64()
}

#[cfg(test)]
#[path = "usage_quota_tests.rs"]
mod tests;
