//! Devin's subscription quota account: the status and model-catalog reads that fill one login's state.

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use charliebot_agents::cli_base::CliHost;
use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::usage::{
  PANEL_FETCHED_AT, PANEL_PLAN_TYPE, PANEL_PROVIDER, PANEL_RESETS_AT, PANEL_UTILIZATION,
  PANEL_WINDOW_MINUTES, PANEL_WINDOWS, QuotaAccount, UsageOps, UsageSourceImpl,
  WEEKLY_WINDOW_MINUTES, mark_expired_windows,
};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};
use tokio::process::Command;

use crate::drivers::devin::logins::{DevinLogin, DevinLogins};
use crate::drivers::devin::options::login_env;
use crate::drivers::devin::quota_state::{DevinQuotaState, model_key};
use crate::shared::quota::{PanelAccount, QuotaRound, ensure_windows, send_usage, usage_client};

const PROVIDER: &str = "devin";
const PROVIDER_LABEL: &str = "Devin";
const STATUS_URL_PATH: &str = "/exa.seat_management_pb.SeatManagementService/GetUserStatus";
const MODEL_CATALOG_ARGS: [&str; 4] = ["models", "list", "--format", "json"];
const DAILY_WINDOW_MINUTES: i64 = 1_440;
/// The quota percentage fields of a plan that reports quota.
const QUOTA_PERCENT_KEYS: [&str; 2] = ["dailyQuotaRemainingPercent", "weeklyQuotaRemainingPercent"];
/// The plan field that holds a Teams login's balance, a string of micro-dollars.
const BALANCE_KEY: &str = "overageBalanceMicros";
const MICROS_PER_DOLLAR: f64 = 1_000_000.0;
/// The panel entry's credits reading, which the usage panel shows as a balance.
const CREDITS_KEY: &str = "credits";

/// The plan account of one Devin login: the login's status endpoint and model catalog.
pub struct DevinQuotaAccount {
  login: Arc<DevinLogin>,
  host: CliHost,
}

impl DevinQuotaAccount {
  pub fn new(login: Arc<DevinLogin>, host: CliHost) -> Self {
    Self { login, host }
  }

  async fn read_round(&self) -> anyhow::Result<Option<Map<String, Value>>> {
    let result = self.fetch_sources().await;
    match result {
      Ok((entry, free_models)) => {
        self.login.state().install_reading(entry.clone(), free_models);
        Ok(Some(entry))
      }
      Err(error) => {
        self.login.state().lock().last_error = format!("{error:#}");
        Err(error)
      }
    }
  }

  async fn fetch_sources(&self) -> anyhow::Result<(Map<String, Value>, HashSet<String>)> {
    let credentials_text = read_credentials(self.login.credentials_path())?;
    let credentials: DevinCredentials = toml::from_str(&credentials_text)
      .map_err(|_| anyhow!("parsing Devin CLI credentials failed"))?;
    let client = usage_client("Devin usage")?;
    let request = json!({
      "metadata": {
        "apiKey": credentials.windsurf_api_key,
        "ideName": "devin",
        "ideVersion": "1.108.2",
        "extensionName": "devin",
        "extensionVersion": "1.108.2",
        "locale": "en"
      }
    });
    // `.json` sets `Content-Type: application/json` when the request carries none.
    let response = send_usage(
      client
        .post(format!("{}{}", credentials.api_server_url.trim_end_matches('/'), STATUS_URL_PATH))
        .header("Connect-Protocol-Version", "1")
        .json(&request),
      "Devin GetUserStatus",
    )
    .await?;
    let status: Value =
      response.json().await.map_err(|_| anyhow!("Devin GetUserStatus response was not JSON"))?;
    let entry = parse_status(&status, UtcDateTime::now())?;
    let devin_bin = self.host.resolve_binary("devin")?;
    let output = Command::new(devin_bin)
      .args(MODEL_CATALOG_ARGS)
      .envs(login_env(self.login.data_home()))
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::null())
      .output()
      .await
      .context("running the Devin model catalog")?;
    if !output.status.success() {
      bail!("Devin model catalog exited with {}", output.status);
    }
    let catalog: Value =
      serde_json::from_slice(&output.stdout).context("parsing the Devin model catalog")?;
    let free_models = free_models(&catalog)?;
    Ok((entry, free_models))
  }
}

impl QuotaRound for DevinQuotaAccount {
  const PROVIDER: &'static str = PROVIDER;
  const PROVIDER_LABEL: &'static str = PROVIDER_LABEL;

  fn label(&self) -> &str {
    self.login.label()
  }

  fn last_error(&self) -> String {
    self.login.state().last_error()
  }

  fn fetch_round(&self) -> BoxFuture<'_, anyhow::Result<Option<Map<String, Value>>>> {
    Box::pin(self.read_round())
  }

  /// The stored entry carries no model catalog, so each model reads as paid until the first fetch names the free ones.
  fn restore(&self, entry: &Map<String, Value>) -> anyhow::Result<()> {
    ensure_windows(entry)?;
    self.login.state().install_reading(entry.clone(), HashSet::new());
    Ok(())
  }

  fn annotate(&self, entry: &mut Map<String, Value>, now: UtcDateTime) -> anyhow::Result<()> {
    let sampled =
      entry.get(PANEL_FETCHED_AT).and_then(Value::as_str).map(UtcDateTime::parse).transpose()?;
    *entry = mark_expired_windows(entry, sampled, now);
    Ok(())
  }
}

/// The Devin usage source: one plan account per login that a devin option runs under.
pub struct DevinUsageSource {
  logins: Arc<DevinLogins>,
}

impl DevinUsageSource {
  pub fn new(logins: Arc<DevinLogins>) -> Self {
    Self { logins }
  }
}

impl UsageSourceImpl for DevinUsageSource {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: false, read: false, live_cli_sessions: false, quota_accounts: true }
  }

  fn quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let host = self.logins.host();
    self
      .logins
      .logins_of(cfg)?
      .into_iter()
      .map(|login| {
        let account = PanelAccount(DevinQuotaAccount::new(login, host.clone()));
        Ok(Arc::new(account) as Arc<dyn QuotaAccount>)
      })
      .collect()
  }
}

/// The windows that a successful reading holds for `option`, with the time it was sampled. `None` for a non-subscription
/// option, for a free model, and before any reading.
pub(crate) fn model_windows(
  state: &DevinQuotaState,
  option: &BackendOption,
) -> anyhow::Result<Option<(Vec<Value>, UtcDateTime)>> {
  if option.billing != Some(PoolBilling::Subscription) {
    return Ok(None);
  }
  let current = state.lock();
  if current.reading.free_models.contains(&model_key(&option.model)) {
    return Ok(None);
  }
  let Some(entry) = current.reading.status.as_ref() else { return Ok(None) };
  let sampled = entry
    .get(PANEL_FETCHED_AT)
    .and_then(Value::as_str)
    .map(UtcDateTime::parse)
    .transpose()?
    .expect("a successful Devin reading carries its sample time");
  let windows = entry
    .get(PANEL_WINDOWS)
    .and_then(Value::as_array)
    .expect("a successful Devin reading carries its windows");
  Ok(Some((windows.clone(), sampled)))
}

/// The text of a login's credentials file. A login with no file is logged out, and its own
/// panel account reports that.
fn read_credentials(path: &Path) -> anyhow::Result<String> {
  std::fs::read_to_string(path).map_err(|error| {
    if error.kind() == std::io::ErrorKind::NotFound {
      anyhow!("Devin login is logged out: no credentials file")
    } else {
      anyhow::Error::new(error).context("reading Devin CLI credentials")
    }
  })
}

#[derive(Deserialize)]
struct DevinCredentials {
  api_server_url: String,
  windsurf_api_key: String,
}

fn parse_status(status: &Value, fetched_at: UtcDateTime) -> anyhow::Result<Map<String, Value>> {
  let plan_status = status
    .get("userStatus")
    .and_then(|value| value.get("planStatus"))
    .and_then(Value::as_object)
    .ok_or_else(|| anyhow!("Devin response has no userStatus.planStatus object"))?;
  let plan = plan_status
    .get("planInfo")
    .and_then(|value| value.get("planName"))
    .and_then(Value::as_str)
    .map(str::to_string);
  let mut entry = Map::from_iter([
    (PANEL_PROVIDER.to_string(), Value::String(PROVIDER.to_string())),
    (PANEL_FETCHED_AT.to_string(), Value::String(fetched_at.to_str())),
  ]);
  let balance = balance_dollars(plan_status)?;
  if let Some(dollars) = balance {
    entry.insert(
      CREDITS_KEY.to_string(),
      json!({"unlimited": false, "balance": dollars, "currency": "USD"}),
    );
  }
  // A balance with no quota percentage is a Teams login, which has no quota window to show.
  let has_quota_percent = QUOTA_PERCENT_KEYS.iter().any(|key| plan_status.contains_key(*key));
  let windows =
    if balance.is_some() && !has_quota_percent { Vec::new() } else { plan_windows(plan_status)? };
  entry.insert(PANEL_WINDOWS.to_string(), Value::Array(windows));
  if let Some(plan) = plan {
    entry.insert(PANEL_PLAN_TYPE.to_string(), Value::String(plan));
  }
  Ok(entry)
}

/// The daily and weekly windows of a plan that reports quota. An omitted quota percentage reads as used up.
/// That reading is an inference: when written, no response of an exhausted personal plan was seen.
fn plan_windows(plan_status: &Map<String, Value>) -> anyhow::Result<Vec<Value>> {
  let remaining = |key: &str| -> anyhow::Result<f64> {
    let Some(value) = plan_status.get(key) else {
      return Ok(0.0);
    };
    value.as_f64().ok_or_else(|| anyhow!("Devin plan field {key} is not numeric"))
  };
  let daily_reset = reset_timestamp(plan_status.get("dailyQuotaResetAtUnix"))?;
  let weekly_reset = reset_timestamp(plan_status.get("weeklyQuotaResetAtUnix"))?;
  Ok(vec![
    quota_window(
      DAILY_WINDOW_MINUTES,
      100.0 - remaining("dailyQuotaRemainingPercent")?,
      daily_reset,
    ),
    quota_window(
      WEEKLY_WINDOW_MINUTES,
      100.0 - remaining("weeklyQuotaRemainingPercent")?,
      weekly_reset,
    ),
  ])
}

/// The balance in dollars from `overageBalanceMicros`, a string of micro-dollars that a Teams login reports. `None` when
/// the plan has no such field.
fn balance_dollars(plan_status: &Map<String, Value>) -> anyhow::Result<Option<f64>> {
  let Some(micros) = plan_status.get(BALANCE_KEY) else { return Ok(None) };
  let micros =
    micros.as_str().ok_or_else(|| anyhow!("Devin plan field {BALANCE_KEY} is not a string"))?;
  let micros: i64 =
    micros.parse().map_err(|_| anyhow!("Devin plan field {BALANCE_KEY} is not an integer"))?;
  Ok(Some(micros as f64 / MICROS_PER_DOLLAR))
}

/// One fixed-length window. The panel names it from its minutes, so it carries no `window_name`.
fn quota_window(minutes: i64, utilization: f64, reset: Option<UtcDateTime>) -> Value {
  let mut window = Map::from_iter([
    (PANEL_WINDOW_MINUTES.to_string(), Value::Number(minutes.into())),
    (PANEL_UTILIZATION.to_string(), json!(utilization)),
  ]);
  if let Some(reset) = reset {
    window.insert(PANEL_RESETS_AT.to_string(), Value::String(reset.to_str()));
  }
  Value::Object(window)
}

fn reset_timestamp(value: Option<&Value>) -> anyhow::Result<Option<UtcDateTime>> {
  let Some(value) = value else { return Ok(None) };
  let seconds = match value {
    Value::Number(number) => number.as_i64(),
    Value::String(text) => text.parse::<i64>().ok(),
    _ => None,
  }
  .ok_or_else(|| anyhow!("Devin quota reset is not an integer Unix timestamp"))?;
  if seconds == 0 {
    return Ok(None);
  }
  let instant = OffsetDateTime::from_unix_timestamp(seconds)
    .context("Devin quota reset is outside the calendar")?;
  let iso =
    instant.to_offset(UtcOffset::UTC).format(&Rfc3339).context("formatting Devin quota reset")?;
  Ok(Some(UtcDateTime::parse(&iso)?))
}

fn free_models(catalog: &Value) -> anyhow::Result<HashSet<String>> {
  let families = catalog
    .get("families")
    .and_then(Value::as_array)
    .ok_or_else(|| anyhow!("Devin model catalog has no families array"))?;
  let mut free = HashSet::new();
  for family in families {
    let variants = family
      .get("variants")
      .and_then(Value::as_array)
      .ok_or_else(|| anyhow!("Devin model family has no variants array"))?;
    for variant in variants {
      let cost_tier = variant.get("cost_tier").and_then(Value::as_str).unwrap_or_default();
      if !cost_tier.trim().eq_ignore_ascii_case("free") {
        continue;
      }
      for field in ["model_uid", "label"] {
        if let Some(value) = variant.get(field).and_then(Value::as_str) {
          free.insert(model_key(value));
        }
      }
    }
  }
  Ok(free)
}

#[cfg(test)]
mod tests {
  use charliebot_services::usage::{PANEL_STATUS_ROWS, PANEL_WINDOW_NAME};
  use serde_json::json;

  use super::*;

  #[test]
  fn parses_the_official_status_shape_and_treats_omitted_quota_as_empty() {
    let fetched_at = UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap();
    let status = json!({
      "userStatus": {"planStatus": {
        "dailyQuotaRemainingPercent": 82,
        "dailyQuotaResetAtUnix": "1794096060",
        "weeklyQuotaResetAtUnix": "1794697260",
        "planInfo": {"planName": "Subscription"}
      }}
    });

    let entry = parse_status(&status, fetched_at).unwrap();

    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_UTILIZATION], 18.0);
    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_WINDOW_MINUTES], 1440);
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_WINDOW_MINUTES], 10080);
    assert!(entry[PANEL_WINDOWS][0].get(PANEL_WINDOW_NAME).is_none());
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_UTILIZATION], 100.0);
    assert_eq!(entry[PANEL_PLAN_TYPE], "Subscription");

    let omitted = parse_status(&json!({"userStatus": {"planStatus": {}}}), fetched_at).unwrap();
    assert_eq!(omitted[PANEL_WINDOWS][0][PANEL_UTILIZATION], 100.0);
    assert_eq!(omitted[PANEL_WINDOWS][1][PANEL_UTILIZATION], 100.0);
  }

  #[test]
  fn a_teams_plan_shows_its_balance_in_dollars_and_no_quota_window() {
    let fetched_at = UtcDateTime::parse("2026-12-18T20:11:00Z").unwrap();
    let status = json!({
      "userStatus": {"planStatus": {
        "overageBalanceMicros": "8437507289",
        "planInfo": {"planName": "Teams", "billingStrategy": "BILLING_STRATEGY_QUOTA"}
      }}
    });

    let entry = parse_status(&status, fetched_at).unwrap();

    assert_eq!(entry[PANEL_WINDOWS], json!([]));
    assert_eq!(entry[CREDITS_KEY]["unlimited"], false);
    assert_eq!(entry[CREDITS_KEY]["currency"], "USD");
    assert!((entry[CREDITS_KEY]["balance"].as_f64().unwrap() - 8437.507289).abs() < 1e-9);
    assert_eq!(entry[PANEL_PLAN_TYPE], "Teams");
  }

  #[test]
  fn free_catalog_marks_only_variants_named_by_the_catalog() {
    let catalog = json!({"families": [{"variants": [
      {"model_uid": "1", "label": "series-1", "cost_tier": "Free"},
      {"model_uid": "2", "label": "series-2", "cost_tier": "Paid"}
    ]}]});

    let free = free_models(&catalog).unwrap();

    assert!(free.contains("1"));
    assert!(free.contains("series-1"));
    assert!(!free.contains("2"));
  }

  #[test]
  fn the_panel_entry_carries_no_member_rows_in_any_state() {
    let root = tempfile::tempdir().unwrap();
    let host = CliHost { path: String::new(), home: root.path().to_path_buf() };
    let login = DevinLogins::new(host.clone()).login(None).unwrap();
    let account = PanelAccount(DevinQuotaAccount::new(login, host));
    let sampled = UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap();
    let mut success = Map::new();
    success.insert(PANEL_FETCHED_AT.to_string(), Value::String(sampled.to_str()));
    success.insert(PANEL_WINDOWS.to_string(), Value::Array(Vec::new()));
    let error = Map::from_iter([("error".to_string(), json!("source failed"))]);
    let pending = Map::from_iter([("pending".to_string(), Value::Bool(true))]);

    for entry in [&success, &error, &pending] {
      let mut marked = entry.clone();
      account.annotate(&mut marked, sampled).unwrap();
      assert!(!marked.contains_key(PANEL_STATUS_ROWS), "{marked:?}");
    }
  }

  #[tokio::test]
  async fn a_logged_out_login_fails_its_own_account_and_keeps_the_others_reading() {
    let root = tempfile::tempdir().unwrap();
    let host = CliHost { path: String::new(), home: root.path().to_path_buf() };
    let logins = DevinLogins::new(host.clone());
    // Neither login has a credentials file here, so the read fails before any request is sent.
    let logged_out = logins.login(Some(root.path().join("logged-out"))).unwrap();
    let logged_in = logins.login(Some(root.path().join("logged-in"))).unwrap();
    let entry = Map::from_iter([(PANEL_FETCHED_AT.to_string(), json!("2026-11-07T08:19:00Z"))]);
    logged_in.state().install_reading(entry, HashSet::new());

    let account = DevinQuotaAccount::new(Arc::clone(&logged_out), host);
    let error = account.fetch_round().await.unwrap_err();

    assert_eq!(format!("{error:#}"), "Devin login is logged out: no credentials file");
    assert_eq!(logged_out.state().last_error(), "Devin login is logged out: no credentials file");
    assert_eq!(logged_in.state().last_error(), "");
    assert!(logged_in.state().lock().reading.status.is_some());
  }
}
