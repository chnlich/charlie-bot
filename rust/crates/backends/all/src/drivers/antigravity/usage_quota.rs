//! Antigravity's CLI quota accounts and the shared model-group readings used by Auto. One account per login: the
//! default `~/.gemini` and each `accounts.antigravity` entry, whose `agy usage` poll runs under a shadow HOME.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use charliebot_agents::cli_base::CliHost;
use charliebot_core::accounts::GEMINI_DIR_NAME;
use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::paths::HOME_ENV;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::usage::{
  FIVE_HOUR_WINDOW_MINUTES, PANEL_FETCHED_AT, PANEL_PROVIDER, PANEL_RESETS_AT, PANEL_STATUS_ROWS,
  PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOW_NAME, PANEL_WINDOWS, QuotaAccount,
  UsageOps, UsageSourceImpl, WEEKLY_WINDOW_MINUTES, mark_expired_windows,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::time::timeout;

use super::envelope;
use super::logins::{self, Login};
use super::options::TYPE_NAME;
use crate::shared::quota::{CachedQuotaState, PanelAccount, QuotaRound};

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

/// What the panel account and the registered model readers share: the models the config names, the last successful
/// response's panel entry and model readings.
#[derive(Default)]
pub struct AntigravityReading {
  configured_models: Vec<String>,
  readings: ModelReadings,
  panel_entry: Option<Map<String, Value>>,
}

/// The state shared by the panel account and the registered model readers.
pub type AntigravityQuotaState = CachedQuotaState<AntigravityReading>;

/// The CLI account of one login that reads `/usage` without opening a model turn.
pub struct AntigravityQuotaAccount {
  host: CliHost,
  login: Login,
  state: Arc<AntigravityQuotaState>,
}

impl AntigravityQuotaAccount {
  pub fn new(host: CliHost, login: Login, state: Arc<AntigravityQuotaState>) -> Self {
    Self { host, login, state }
  }

  /// The models the subscription options of this login name, sorted and deduplicated.
  fn configured_models(
    cfg: &CharlieBotConfig,
    login: &Login,
    default_dir: &Path,
  ) -> anyhow::Result<Vec<String>> {
    let mut models = Vec::new();
    for option in &cfg.backends.options {
      if option.backend_type != TYPE_NAME || option.billing != Some(PoolBilling::Subscription) {
        continue;
      }
      if logins::option_login(cfg, option, default_dir)?.label == login.label {
        models.push(option.model.clone());
      }
    }
    models.sort();
    models.dedup();
    Ok(models)
  }

  async fn read_round(&self) -> anyhow::Result<Option<Map<String, Value>>> {
    let models = self.state.lock().reading.configured_models.clone();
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
    // An extra login fails fast when its token file is absent: `agy usage` would only report the same absence
    // through a slower spawn. The default login's token may live in the keyring, so it is never pre-checked.
    if !self.login.is_default() && !self.login.token_path().is_file() {
      bail!(
        "Antigravity login {:?} has no OAuth token at {}, sign in again",
        self.login.label,
        self.login.token_path().display()
      );
    }
    let agy = self.host.resolve_binary("agy")?;
    // `agy usage` takes no `--gemini-dir`, so an extra login polls under a scratch HOME whose `.gemini` symlinks to
    // its gemini dir. The real HOME is never touched, and no token is copied.
    let shadow = if self.login.is_default() {
      None
    } else {
      Some(shadow_home(&self.login.gemini_dir).context("preparing the usage poll's HOME")?)
    };
    let mut command = Command::new(agy);
    command
      .args(["usage", "--json"])
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .kill_on_drop(true);
    if let Some(shadow) = &shadow {
      command.env(HOME_ENV, shadow.path()).env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
      command.envs(logins::file_token_storage_env());
    }
    let output = timeout(Duration::from_secs(30), command.output())
      .await
      .context("the Antigravity usage command timed out")?
      .context("running the Antigravity usage command")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    let stderr = &stderr[..stderr.floor_char_boundary(256.min(stderr.len()))];
    let parse = || {
      if !output.status.success() {
        bail!("Antigravity usage command exited with {}", output.status);
      }
      let response: Value =
        serde_json::from_slice(&output.stdout).context("parsing the Antigravity usage response")?;
      parse_usage(&response, models, UtcDateTime::now())
    };
    match parse() {
      Err(error) if !stderr.is_empty() => bail!("{error:#}: {stderr}"),
      result => result,
    }
  }
}

/// A scratch HOME whose `.gemini` is a symlink to the login's gemini dir, so `agy usage` reads that login's state.
/// The caller holds the returned dir for the command's life.
fn shadow_home(gemini_dir: &Path) -> std::io::Result<tempfile::TempDir> {
  let shadow = tempfile::tempdir()?;
  std::os::unix::fs::symlink(gemini_dir, shadow.path().join(GEMINI_DIR_NAME))?;
  Ok(shadow)
}

impl QuotaRound for AntigravityQuotaAccount {
  const PROVIDER: &'static str = PROVIDER;
  const PROVIDER_LABEL: &'static str = PROVIDER_LABEL;

  fn label(&self) -> &str {
    &self.login.label
  }

  fn last_error(&self) -> String {
    self.state.last_error()
  }

  fn fetch_round(&self) -> BoxFuture<'_, anyhow::Result<Option<Map<String, Value>>>> {
    Box::pin(self.read_round())
  }

  fn restore(&self, entry: &Map<String, Value>) -> anyhow::Result<()> {
    let sampled = UtcDateTime::parse(
      entry.get(PANEL_FETCHED_AT).and_then(Value::as_str).context("missing quota sample time")?,
    )?;
    let windows = entry
      .get(PANEL_WINDOWS)
      .and_then(Value::as_array)
      .filter(|windows| !windows.is_empty())
      .context("missing quota windows")?;
    let mut groups = HashMap::<&str, Vec<Value>>::new();
    for window in windows {
      let (duration, name) = window[PANEL_WINDOW_NAME]
        .as_str()
        .and_then(|label| label.split_once(' '))
        .filter(|(_, name)| !name.trim().is_empty())
        .context("missing quota group name")?;
      let minutes = match duration {
        "5h" => FIVE_HOUR_WINDOW_MINUTES as i64,
        "7d" => WEEKLY_WINDOW_MINUTES,
        _ => bail!("unsupported quota window {duration:?}"),
      };
      if window[PANEL_WINDOW_MINUTES].as_i64() != Some(minutes)
        || !window[PANEL_UTILIZATION].is_number()
      {
        bail!("invalid quota window for {name:?}");
      }
      let reset = window[PANEL_RESETS_AT].as_str().context("missing quota reset field")?;
      if !reset.is_empty() {
        UtcDateTime::parse(reset)?;
      }
      groups.entry(name).or_default().push(window.clone());
    }

    let mut readings = ModelReadings::new();
    for model in &self.state.lock().reading.configured_models {
      let mut matches = groups.iter().filter(|(name, _)| {
        let families = match **name {
          "Gemini Models" => "Gemini",
          "Claude and GPT models" => "Claude, GPT",
          other => other,
        };
        matches_family(families, model)
      });
      if let (Some((&name, windows)), None) = (matches.next(), matches.next()) {
        readings.insert(
          model.clone(),
          ModelReading { group: name.to_string(), windows: windows.clone(), sampled },
        );
      }
    }
    self.state.install_reading(entry.clone(), readings);
    Ok(())
  }

  fn annotate(&self, entry: &mut Map<String, Value>, now: UtcDateTime) -> anyhow::Result<()> {
    let state = self.state.lock();
    // The panel retains entries by label even when a reload points the label at another directory.
    if entry.contains_key(PANEL_WINDOWS) {
      if let Some(current) = &state.reading.panel_entry {
        entry.extend(current.clone());
      } else {
        entry.remove(PANEL_WINDOWS);
        entry.remove(PANEL_FETCHED_AT);
        if state.last_error.is_empty() {
          entry.insert("pending".into(), json!(true));
        } else {
          entry.insert("error".into(), json!(state.last_error));
        }
      }
    }
    let sampled =
      entry.get(PANEL_FETCHED_AT).and_then(Value::as_str).map(UtcDateTime::parse).transpose()?;
    let has_error = !state.last_error.is_empty() && !entry.contains_key("error");
    *entry = mark_expired_windows(entry, sampled, now);
    if has_error {
      entry.insert(
        PANEL_STATUS_ROWS.to_string(),
        json!([{ "name": PROVIDER_LABEL, "state": "error", "message": state.last_error }]),
      );
    }
    Ok(())
  }
}

impl AntigravityQuotaState {
  /// Store a successful response's panel entry and its model readings, as a fetch round does.
  pub(crate) fn install_reading(&self, entry: Map<String, Value>, readings: ModelReadings) {
    let mut current = self.lock();
    current.reading.panel_entry = Some(entry);
    current.reading.readings = readings;
    current.last_error.clear();
  }
}

/// The quota state of every login, keyed by the login itself, so a config reload keeps each login's cached reading.
#[derive(Default)]
pub struct AntigravityQuotaStates {
  states: Mutex<HashMap<Login, Arc<AntigravityQuotaState>>>,
}

impl AntigravityQuotaStates {
  /// The state of the login, created on first use.
  pub fn state(&self, login: &Login) -> Arc<AntigravityQuotaState> {
    Arc::clone(
      self
        .states
        .lock()
        .expect("the quota states are not poisoned")
        .entry(login.clone())
        .or_default(),
    )
  }
}

/// The source implementation registers one CLI quota account per login that a subscription option names.
pub struct AntigravityUsageSource {
  host: CliHost,
  states: Arc<AntigravityQuotaStates>,
  accounts: Mutex<HashMap<Login, Arc<PanelAccount<AntigravityQuotaAccount>>>>,
}

impl AntigravityUsageSource {
  pub fn new(host: CliHost, states: Arc<AntigravityQuotaStates>) -> Self {
    Self { host, states, accounts: Mutex::default() }
  }
}

impl UsageSourceImpl for AntigravityUsageSource {
  fn ops(&self) -> UsageOps {
    UsageOps { logs: false, read: false, live_cli_sessions: false, quota_accounts: true }
  }

  fn quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let default_dir = logins::default_home(&self.host);
    let mut accounts = Vec::new();
    for login in logins::all(cfg, default_dir.clone()) {
      let models = AntigravityQuotaAccount::configured_models(cfg, &login, &default_dir)?;
      if models.is_empty() {
        continue;
      }
      let state = self.states.state(&login);
      state.lock().reading.configured_models = models;
      let mut cache = self.accounts.lock().expect("the account cache is not poisoned");
      let account = cache.entry(login.clone()).or_insert_with(|| {
        Arc::new(PanelAccount(AntigravityQuotaAccount::new(self.host.clone(), login, state)))
      });
      accounts.push(account.clone() as Arc<dyn QuotaAccount>);
    }
    Ok(accounts)
  }
}

/// The model's reading for the account provider: `None` for a non-subscription option, or a model whose group no
/// successful response of the login has read yet.
pub(crate) fn model_reading(
  states: &AntigravityQuotaStates,
  login: &Login,
  option: &BackendOption,
) -> Option<ModelReading> {
  if option.billing != Some(PoolBilling::Subscription) {
    return None;
  }
  states.state(login).lock().reading.readings.get(&option.model).cloned()
}

fn parse_usage(
  response: &Value,
  models: &[String],
  fetched_at: UtcDateTime,
) -> anyhow::Result<ParsedUsage> {
  let status =
    envelope::status(response).ok_or_else(|| anyhow!("Antigravity response has no status"))?;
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
    let windows = buckets
      .iter()
      .map(|bucket| parse_bucket(bucket, group_name))
      .collect::<anyhow::Result<Vec<_>>>()?;
    if windows.is_empty() {
      bail!("Antigravity quota group for model {model:?} has no quota windows");
    }
    let description = group.get("description").and_then(Value::as_str).unwrap_or_default();
    if seen_groups.insert((group_name.to_string(), description.to_string())) {
      panel_windows.extend(windows.iter().cloned());
    }
    by_model.insert(
      model.clone(),
      ModelReading { group: group_name.to_string(), windows, sampled: fetched_at },
    );
  }

  let entry = Map::from_iter([
    (PANEL_PROVIDER.to_string(), Value::String(PROVIDER.to_string())),
    (PANEL_FETCHED_AT.to_string(), Value::String(fetched_at.to_str())),
    (PANEL_WINDOWS.to_string(), Value::Array(panel_windows)),
  ]);
  Ok((entry, by_model))
}

fn group_matches(group: &Value, model: &str) -> bool {
  let description = group.get("description").and_then(Value::as_str).unwrap_or_default();
  let families = description
    .strip_prefix("Models within this group:")
    .unwrap_or_else(|| group.get("name").and_then(Value::as_str).unwrap_or_default());
  matches_family(families, model)
}

fn matches_family(families: &str, model: &str) -> bool {
  let model_parts: HashSet<String> = model_tokens(model).into_iter().collect();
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
    "5h" => ("5h", FIVE_HOUR_WINDOW_MINUTES as i64),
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
  let display_name = if group_name.is_empty() {
    duration_label.to_string()
  } else {
    format!("{duration_label} {group_name}")
  };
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
  use std::path::PathBuf;

  use charliebot_core::accounts::AntigravityAccount;
  use charliebot_services::usage::{PANEL_SCOPE_LABEL, PANEL_WINDOW_NAME};
  use serde_json::json;

  use super::*;

  #[test]
  fn restart_keeps_the_panel_and_recovers_only_unambiguous_model_readings() {
    let sampled = UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap();
    let models = vec!["gemini-pro".to_string(), "claude-medium".to_string()];
    let group = |name: &str, family: &str| {
      json!({
        "name": name, "description": format!("Models within this group: {family}"),
        "buckets": [
          {"window": "weekly", "remaining_fraction": 0.0, "reset_time": "2026-11-14T08:19:00Z"},
          {"window": "5h", "remaining_fraction": 0.5, "reset_time": "2026-11-07T12:00:00Z"}
        ]
      })
    };
    let response = json!({"status":"SUCCESS","command":{"data":{"groups":[
      group("Gemini Models", "Gemini"), group("Claude and GPT models", "Claude, GPT")
    ]}}});
    let (entry, fetched) = parse_usage(&response, &models, sampled).unwrap();
    let stored = serde_json::to_vec(&entry).unwrap();
    let mut restored: Map<String, Value> = serde_json::from_slice(&stored).unwrap();
    let state = Arc::new(AntigravityQuotaState::default());
    let account = AntigravityQuotaAccount::new(
      CliHost { path: String::new(), home: PathBuf::new() },
      Login { label: "main".into(), gemini_dir: PathBuf::new() },
      state.clone(),
    );
    let mut configured = models.clone();
    configured.extend(["gpt-mini".into(), "unknown".into(), "gemini-claude".into()]);
    state.lock().reading.configured_models = configured;
    account.restore(&restored).unwrap();
    account.annotate(&mut restored, sampled).unwrap();
    assert_eq!(restored[PANEL_WINDOWS], entry[PANEL_WINDOWS]);
    assert!(!restored.contains_key("pending"));
    let readings = state.lock().reading.readings.clone();
    assert_eq!(readings.len(), 3);
    for model in models {
      assert_eq!(readings[&model].sampled, sampled);
      assert_eq!(readings[&model].group, fetched[&model].group);
      assert_eq!(readings[&model].windows, fetched[&model].windows);
    }
    assert_eq!(readings["gpt-mini"].group, "Claude and GPT models");
    restored.get_mut(PANEL_WINDOWS).unwrap()[0][PANEL_WINDOW_NAME] = json!("broken");
    assert!(account.restore(&restored).is_err());
  }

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

    let (entry, readings) = parse_usage(
      &response,
      &["model-alpha-1-high".to_string()],
      UtcDateTime::parse("2026-11-07T08:19:00Z").unwrap(),
    )
    .unwrap();

    assert_eq!(entry[PANEL_WINDOWS][0][PANEL_WINDOW_NAME], "7d Model Alpha");
    let utilization =
      readings["model-alpha-1-high"].windows[0][PANEL_UTILIZATION].as_f64().unwrap();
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

  #[tokio::test]
  #[ignore = "integration"]
  async fn polls_isolate_logins_and_clear_cached_errors_on_recovery() {
    use charliebot_shell_harness::write_executable;
    use std::fs;
    let root = tempfile::tempdir().unwrap();
    let host = CliHost { path: root.path().display().to_string(), home: root.path().into() };
    let binary = root.path().join("agy");
    write_executable(
      &binary,
      r#"#!/bin/sh
set -eu
test "$*" = "usage --json"
base=${0%/*}
if test "$HOME" != "$(cat "$base/home")"; then
  test "$(readlink "$HOME/.gemini")" = "$base/second"
  test "$AGY_CLI_FORCE_FILE_TOKEN_STORAGE" = 1
  test "$AGY_CLI_DISABLE_AUTO_UPDATE" = true
  echo "$HOME" > "$base/shadow"
  if test -f "$base/fail"; then echo expired >&2; exit 1; fi
  if test -f "$base/invalid"; then echo malformed >&2; exit 0; fi
fi
echo '{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Series 1","description":"Series 1","buckets":[{"window":"5h","remaining_fraction":0.75,"reset_time":"2099-01-01T00:00:00Z"}]}]}}}'
"#,
    );
    fs::write(root.path().join("home"), std::env::var(HOME_ENV).unwrap()).unwrap();
    let account = |label: &str| {
      let state = Arc::new(AntigravityQuotaState::default());
      state.lock().reading.configured_models = vec!["series-1".into()];
      AntigravityQuotaAccount::new(
        host.clone(),
        Login { label: label.into(), gemini_dir: root.path().join(label) },
        state,
      )
    };
    let main = account("main");
    let second = account("second");
    let token = second.login.token_path();
    fs::create_dir_all(token.parent().unwrap()).unwrap();
    fs::write(&token, "").unwrap();
    let cached = second.read_round().await.unwrap().unwrap();
    let shadow = fs::read_to_string(root.path().join("shadow")).unwrap();
    assert!(!Path::new(shadow.trim()).exists());
    for (flag, message) in [("fail", "expired"), ("invalid", "malformed")] {
      let path = root.path().join(flag);
      fs::write(&path, "").unwrap();
      assert!(second.read_round().await.is_err());
      assert!(main.read_round().await.unwrap().is_some());
      let mut entry = cached.clone();
      second.annotate(&mut entry, UtcDateTime::now()).unwrap();
      assert_eq!(entry[PANEL_STATUS_ROWS][0]["state"], "error");
      assert!(entry[PANEL_STATUS_ROWS][0]["message"].as_str().unwrap().contains(message));
      assert_eq!(entry[PANEL_WINDOWS], cached[PANEL_WINDOWS]);
      fs::remove_file(path).unwrap();
      let mut fresh = second.read_round().await.unwrap().unwrap();
      second.annotate(&mut fresh, UtcDateTime::now()).unwrap();
      assert!(!fresh.contains_key(PANEL_STATUS_ROWS));
    }
  }

  #[tokio::test]
  async fn an_extra_login_without_its_token_fails_before_spawning_agy() {
    let host = CliHost { path: String::new(), home: PathBuf::new() };
    let login =
      Login { label: "second".into(), gemini_dir: PathBuf::from("/synthetic/missing-gemini") };
    let account =
      AntigravityQuotaAccount::new(host, login, Arc::new(AntigravityQuotaState::default()));
    let error = account.fetch_usage(&["m".to_string()]).await.unwrap_err();
    assert!(error.to_string().contains("no OAuth token"), "{error}");
  }

  #[test]
  fn quota_accounts_cover_each_login_that_a_subscription_option_names() {
    let host = CliHost { path: String::new(), home: "/synthetic/home".into() };
    let source = AntigravityUsageSource::new(host, Arc::new(AntigravityQuotaStates::default()));
    let mut cfg = charliebot_core::test_support::synthetic_config("/synthetic/home");
    let subscription = |id: &str, model: &str| {
      crate::shared::test_support::backend_option(
        id,
        TYPE_NAME,
        model,
        Some(PoolBilling::Subscription),
      )
    };
    let mut on_second = subscription("agy-second", "gemini-3-pro");
    on_second.type_fields.insert(serde_yaml::Value::String("account".into()), "second".into());
    cfg.backends.options = vec![
      subscription("agy-main", "gemini-3-pro"),
      on_second,
      crate::shared::test_support::backend_option(
        "agy-payg",
        TYPE_NAME,
        "gemini-3-flash",
        Some(PoolBilling::Payg),
      ),
    ];
    cfg.accounts.antigravity = vec![AntigravityAccount {
      label: "second".into(),
      config_dir: "/synthetic/gemini-two".into(),
    }];

    let accounts = source.quota_accounts(&cfg).unwrap();
    let labels: Vec<String> = accounts.iter().map(|account| account.label().to_string()).collect();
    assert_eq!(labels, vec!["main".to_string(), "second".to_string()]);
    cfg.accounts.antigravity[0].config_dir = "/synthetic/reloaded".into();
    let reloaded = source.quota_accounts(&cfg).unwrap();
    assert!(Arc::ptr_eq(&accounts[0], &reloaded[0]));
    assert!(!Arc::ptr_eq(&accounts[1], &reloaded[1]));
    let mut old = Map::from_iter([(PANEL_WINDOWS.to_string(), json!([{}]))]);
    reloaded[1].annotate(&mut old, UtcDateTime::now()).unwrap();
    assert!(!old.contains_key(PANEL_WINDOWS));
    cfg.backends.options.remove(1);
    assert_eq!(source.quota_accounts(&cfg).unwrap().len(), 1);
  }
}
