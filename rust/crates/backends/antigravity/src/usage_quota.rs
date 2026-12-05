//! Antigravity's CLI quota account and the shared model-group readings used by Auto.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, anyhow, bail};
use charliebot_agents::cli_base::CliHost;
use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::backend::{MemberReading, MemberReadingFn};
use charliebot_registry::usage::{
  DEFAULT_ACCOUNT_LABEL, PANEL_FETCHED_AT, PANEL_PROVIDER, PANEL_RESETS_AT, PANEL_STATUS_ROWS, PANEL_UTILIZATION,
  PANEL_WINDOW_MINUTES, PANEL_WINDOW_NAME, PANEL_WINDOWS, QuotaAccount, UsageOps, UsageSourceImpl,
  WEEKLY_WINDOW_MINUTES, mark_expired_windows, member_reading_from_windows,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::process::Command;

use super::envelope;
use super::options::TYPE_NAME;

const PROVIDER: &str = "antigravity";
const PROVIDER_LABEL: &str = "Antigravity";
/// One model's reading: the name of its quota group, which the group's buckets are keyed by, the group's windows and
/// the time of the successful response that carried them.
#[derive(Clone, Debug)]
pub(crate) struct ModelReading {
  pub(crate) group: String,
  pub(crate) windows: Vec<Value>,
  pub(crate) sampled: UtcDateTime,
}

type ModelReadings = HashMap<String, ModelReading>;
type ParsedUsage = (Map<String, Value>, ModelReadings);

/// The state shared by the panel account and the registered model readers.
#[derive(Default)]
pub struct AntigravityQuotaState {
  current: Mutex<QuotaState>,
}

#[derive(Default)]
struct QuotaState {
  last_error: String,
  configured_models: Vec<String>,
  readings: ModelReadings,
  panel_entry: Option<Map<String, Value>>,
}

/// The CLI account that reads `/usage` without opening a model turn.
pub struct AntigravityQuotaAccount {
  host: CliHost,
  state: Arc<AntigravityQuotaState>,
}

impl AntigravityQuotaAccount {
  pub fn new(host: CliHost, state: Arc<AntigravityQuotaState>) -> Self {
    Self { host, state }
  }

  fn set_models(&self, cfg: &CharlieBotConfig) {
    let mut models: Vec<String> = cfg
      .backends
      .options
      .iter()
      .filter(|option| option.backend_type == TYPE_NAME && option.billing == Some(PoolBilling::Subscription))
      .map(|option| option.model.clone())
      .collect();
    models.sort();
    models.dedup();
    self.state.lock().configured_models = models;
  }

  async fn fetch_round(&self) -> anyhow::Result<Option<Map<String, Value>>> {
    let models = self.state.lock().configured_models.clone();
    if models.is_empty() {
      return Ok(None);
    }
    let result = self.fetch_usage(&models).await;
    match result {
      Ok((entry, readings)) => {
        self.state.install_reading(entry.clone(), readings);
        Ok(Some(entry))
      }
      Err(error) => {
        self.state.lock().last_error = format!("{error:#}");
        Err(error)
      }
    }
  }

  async fn fetch_usage(&self, models: &[String]) -> anyhow::Result<ParsedUsage> {
    let agy = self.host.resolve_binary("agy")?;
    let output = Command::new(agy)
      .args(["-p", "/usage", "--output-format", "json"])
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::null())
      .output()
      .await
      .context("running the Antigravity usage command")?;
    if !output.status.success() {
      bail!("Antigravity usage command exited with {}", output.status);
    }
    let response: Value = serde_json::from_slice(&output.stdout).context("parsing the Antigravity usage response")?;
    let (entry, readings) = parse_usage(&response, models, UtcDateTime::now())?;
    Ok((entry, readings))
  }

  fn mark_expired(&self, entry: &Map<String, Value>, now: UtcDateTime) -> anyhow::Result<Map<String, Value>> {
    let sampled = entry.get(PANEL_FETCHED_AT).and_then(Value::as_str).map(UtcDateTime::parse).transpose()?;
    let mut marked = mark_expired_windows(entry, sampled, now);
    let state = self.state.lock();
    if state.last_error.starts_with("Antigravity model ") && !entry.contains_key("error") {
      marked.insert(
        PANEL_STATUS_ROWS.to_string(),
        json!([{ "name": "Antigravity", "state": "error", "message": state.last_error }]),
      );
    }
    Ok(marked)
  }
}

impl QuotaAccount for AntigravityQuotaAccount {
  fn provider(&self) -> &str {
    PROVIDER
  }

  fn provider_label(&self) -> &str {
    PROVIDER_LABEL
  }

  fn label(&self) -> &str {
    DEFAULT_ACCOUNT_LABEL
  }

  fn last_error(&self) -> String {
    self.state.lock().last_error.clone()
  }

  fn fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>> {
    Box::pin(self.fetch_round())
  }

  fn mark_expired(&self, entry: &Map<String, Value>, now: UtcDateTime) -> anyhow::Result<Map<String, Value>> {
    AntigravityQuotaAccount::mark_expired(self, entry, now)
  }
}

impl AntigravityQuotaState {
  fn lock(&self) -> MutexGuard<'_, QuotaState> {
    self.current.lock().expect("the Antigravity quota state is not poisoned")
  }

  /// The Auto member reader backed only by the last successful `/usage` response.
  /// Store a successful response's panel entry and its model readings, as a fetch round does.
  pub(crate) fn install_reading(&self, entry: Map<String, Value>, readings: ModelReadings) {
    let mut current = self.lock();
    current.panel_entry = Some(entry);
    current.readings = readings;
    current.last_error.clear();
  }

  pub fn member_reading(state: Arc<Self>) -> MemberReadingFn {
    Arc::new(move |_cfg, option, now| read_member(&state, option, now))
  }
}

/// The source implementation registers the CLI quota account.
pub struct AntigravityUsageSource {
  account: Arc<AntigravityQuotaAccount>,
}

impl AntigravityUsageSource {
  pub fn new(account: Arc<AntigravityQuotaAccount>) -> Self {
    Self { account }
  }
}

impl UsageSourceImpl for AntigravityUsageSource {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: false, read: false, live_cli_sessions: false, quota_accounts: true, sweep: false }
  }

  fn quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    self.account.set_models(cfg);
    if self.account.state.lock().configured_models.is_empty() {
      return Ok(Vec::new());
    }
    Ok(vec![Arc::clone(&self.account) as Arc<dyn QuotaAccount>])
  }
}

fn read_member(
  state: &AntigravityQuotaState,
  option: &BackendOption,
  now: UtcDateTime,
) -> anyhow::Result<Option<MemberReading>> {
  if option.billing != Some(PoolBilling::Subscription) {
    return Ok(None);
  }
  let Some(reading) = state.lock().readings.get(&option.model).cloned() else { return Ok(None) };
  member_reading_from_windows(&reading.windows, reading.sampled, now)
}

/// The model's reading for the account provider: `None` for a non-subscription option, or a model whose group no
/// successful response has read yet.
pub(crate) fn model_reading(state: &AntigravityQuotaState, option: &BackendOption) -> Option<ModelReading> {
  if option.billing != Some(PoolBilling::Subscription) {
    return None;
  }
  state.lock().readings.get(&option.model).cloned()
}

fn parse_usage(response: &Value, models: &[String], fetched_at: UtcDateTime) -> anyhow::Result<ParsedUsage> {
  let status = envelope::status(response).ok_or_else(|| anyhow!("Antigravity response has no status"))?;
  if status != envelope::SUCCESS {
    bail!("Antigravity usage status is {status}");
  }
  let groups = response
    .get("command")
    .and_then(|value| value.get("data"))
    .and_then(|value| value.get("groups"))
    .and_then(Value::as_array)
    .ok_or_else(|| anyhow!("Antigravity response has no command.data.groups array"))?;

  let mut by_model = HashMap::new();
  let mut panel_windows = Vec::new();
  let mut seen_groups = HashSet::new();
  for model in models {
    let matches: Vec<_> = groups.iter().filter(|group| group_matches(group, model)).collect();
    if matches.is_empty() {
      bail!("Antigravity model {model:?} matched no quota group");
    }
    if matches.len() > 1 {
      bail!("Antigravity model {model:?} matched multiple quota groups");
    }
    let group = matches[0];
    let group_name = group.get("name").and_then(Value::as_str).unwrap_or_default();
    let buckets = group
      .get("buckets")
      .and_then(Value::as_array)
      .ok_or_else(|| anyhow!("Antigravity quota group for model {model:?} has no buckets array"))?;
    let windows = buckets.iter().map(|bucket| parse_bucket(bucket, group_name)).collect::<anyhow::Result<Vec<_>>>()?;
    if windows.is_empty() {
      bail!("Antigravity quota group for model {model:?} has no quota windows");
    }
    let description = group.get("description").and_then(Value::as_str).unwrap_or_default();
    if seen_groups.insert((group_name.to_string(), description.to_string())) {
      panel_windows.extend(windows.iter().cloned());
    }
    by_model.insert(model.clone(), ModelReading { group: group_name.to_string(), windows, sampled: fetched_at });
  }

  let entry = Map::from_iter([
    (PANEL_PROVIDER.to_string(), Value::String(PROVIDER.to_string())),
    (PANEL_FETCHED_AT.to_string(), Value::String(fetched_at.to_str())),
    (PANEL_WINDOWS.to_string(), Value::Array(panel_windows)),
  ]);
  Ok((entry, by_model))
}

fn group_matches(group: &Value, model: &str) -> bool {
  let model_parts: HashSet<String> = model_tokens(model).into_iter().collect();
  let description = group.get("description").and_then(Value::as_str).unwrap_or_default();
  let families = description
    .strip_prefix("Models within this group:")
    .unwrap_or_else(|| group.get("name").and_then(Value::as_str).unwrap_or_default());
  families.split(',').any(|family| {
    let parts = model_tokens(family);
    !parts.is_empty() && parts.iter().all(|part| model_parts.contains(part))
  })
}

fn model_tokens(value: &str) -> Vec<String> {
  value
    .rsplit('/')
    .next()
    .unwrap_or(value)
    .split(|character: char| !character.is_ascii_alphanumeric())
    .filter(|token| !token.is_empty() && !token.bytes().all(|byte| byte.is_ascii_digit()))
    .map(str::to_ascii_lowercase)
    .collect()
}

fn parse_bucket(bucket: &Value, group_name: &str) -> anyhow::Result<Value> {
  let window_name = bucket
    .get("window")
    .and_then(Value::as_str)
    .ok_or_else(|| anyhow!("Antigravity quota bucket has no window name"))?;
  let (duration_label, minutes) = match window_name {
    "5h" => ("5h", 300),
    "weekly" => ("7d", WEEKLY_WINDOW_MINUTES),
    other => bail!("Antigravity quota window {other:?} is not a supported model-group window"),
  };
  let remaining = bucket
    .get("remaining_fraction")
    .and_then(Value::as_f64)
    .ok_or_else(|| anyhow!("Antigravity quota bucket has no numeric remaining_fraction"))?;
  let reset = bucket
    .get("reset_time")
    .and_then(Value::as_str)
    .filter(|value| !value.is_empty())
    .map(UtcDateTime::parse)
    .transpose()?
    .filter(|reset| reset.into_inner().unix_timestamp() != 0);
  let display_name =
    if group_name.is_empty() { duration_label.to_string() } else { format!("{duration_label} {group_name}") };
  let mut window = Map::from_iter([
    (PANEL_WINDOW_MINUTES.to_string(), Value::Number(minutes.into())),
    (PANEL_WINDOW_NAME.to_string(), Value::String(display_name)),
    (PANEL_UTILIZATION.to_string(), json!(100.0 - remaining * 100.0)),
  ]);
  let resets_at = reset.map(|reset| reset.to_str()).unwrap_or_default();
  window.insert(PANEL_RESETS_AT.to_string(), Value::String(resets_at));
  Ok(Value::Object(window))
}

#[cfg(test)]
mod tests {
  use charliebot_registry::usage::{PANEL_SCOPE_LABEL, PANEL_WINDOW_NAME};
  use serde_json::json;

  use super::*;

  #[test]
  fn parses_the_usage_envelope_and_selects_the_configured_group_windows() {
    let response = json!({"status": "SUCCESS", "command": {"data": {"groups": [
      {"name": "Series 1", "description": "Models within this group: Series 1", "buckets": [
        {"window": "weekly", "remaining_fraction": 0.75, "reset_time": "2026-11-14T08:19:00Z"},
        {"window": "5h", "remaining_fraction": 0.92, "reset_time": "1970-01-01T00:00:00Z"}
      ]}
    ]}}});
    let sampled = UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap();

    let (entry, readings) = parse_usage(&response, &["series-1".to_string()], sampled).unwrap();

    assert_eq!(entry[PANEL_WINDOWS].as_array().unwrap().len(), 2);
    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_WINDOW_MINUTES], 10080);
    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_WINDOW_NAME], "7d Series 1");
    assert!(entry[PANEL_WINDOWS][0].get(PANEL_SCOPE_LABEL).is_none());
    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_UTILIZATION], 25.0);
    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_RESETS_AT], "2026-11-14T08:19:00Z");
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_WINDOW_MINUTES], 300);
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_WINDOW_NAME], "5h Series 1");
    assert!(entry[PANEL_WINDOWS][1].get(PANEL_SCOPE_LABEL).is_none());
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_UTILIZATION], 8.0);
    assert_eq!(entry[PANEL_WINDOWS][1][PANEL_RESETS_AT], "");
    assert_eq!(readings.get("series-1").unwrap().windows.len(), 2);
  }

  #[test]
  fn resolves_a_model_variant_to_its_unique_best_matching_group() {
    let response = json!({"status": "SUCCESS", "command": {"data": {"groups": [
      {"name": "Model Alpha", "description": "Model family Alpha", "buckets": [
        {"window": "weekly", "remaining_fraction": 0.95, "reset_time": "2026-11-14T08:19:00Z"}
      ]},
      {"name": "Model Beta", "description": "Model family Beta", "buckets": [
        {"window": "weekly", "remaining_fraction": 0.85, "reset_time": "2026-11-14T08:19:00Z"}
      ]}
    ]}}});

    let (entry, readings) =
      parse_usage(&response, &["model-alpha-1-high".to_string()], UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap())
        .unwrap();

    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_WINDOW_NAME], "7d Model Alpha");
    let utilization = readings["model-alpha-1-high"].windows[0][PANEL_UTILIZATION].as_f64().unwrap();
    assert!((utilization - 5.0).abs() < 1e-9);
  }

  #[test]
  fn rejects_zero_and_multiple_group_matches_with_the_model_name() {
    let group = json!({"name": "Series 1", "description": "Series 1", "buckets": []});
    assert!(
      parse_usage(
        &json!({"status": "SUCCESS", "command": {"data": {"groups": []}}}),
        &["series-1".to_string()],
        UtcDateTime::now(),
      )
      .unwrap_err()
      .to_string()
      .contains("series-1")
    );
    assert!(
      parse_usage(
        &json!({"status": "SUCCESS", "command": {"data": {"groups": [group.clone(), group]}}}),
        &["series-1".to_string()],
        UtcDateTime::now(),
      )
      .unwrap_err()
      .to_string()
      .contains("series-1")
    );
  }

  #[test]
  fn matches_the_listed_family_not_a_shared_word() {
    let group = json!({"name": "Series Models", "description": "Models within this group: Series Alpha, Series Beta"});
    assert!(group_matches(&group, "series-alpha-1-high"));
    assert!(!group_matches(&group, "series-other-1"));
  }

  #[test]
  fn a_group_matching_error_is_visible_with_the_previous_reading() {
    let state = Arc::new(AntigravityQuotaState::default());
    state.lock().last_error = "Antigravity model \"unknown\" matched no quota group".into();
    let host = CliHost { path: String::new(), home: std::path::PathBuf::new() };
    let account = AntigravityQuotaAccount::new(host, state);
    let entry = Map::from_iter([(PANEL_WINDOWS.to_string(), json!([]))]);
    let marked = account.mark_expired(&entry, UtcDateTime::now()).unwrap();
    assert_eq!(marked[PANEL_WINDOWS], json!([]));
    assert_eq!(marked[PANEL_STATUS_ROWS][0]["message"], "Antigravity model \"unknown\" matched no quota group");
  }
}
