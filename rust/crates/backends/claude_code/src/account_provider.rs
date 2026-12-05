//! The Claude Code logins as account providers. Each login of `accounts.claude` is a slot of every `cc-claude` option.
//!
//! A login's usage comes from the observations the pool already keeps: the usage panel's windows and the live
//! `rate_limit_event` stream. The provider starts no polling of its own.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::anyhow;
use charliebot_agents::slot_scoring::FIVE_HOUR_WINDOW_MINUTES;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::model_id;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, QuotaWindowReading, option_bucket, quota_windows,
};
use charliebot_registry::backend::Env;
use charliebot_registry::usage::PANEL_SCOPE_LABEL;
use serde_json::Value;

use crate::claude_accounts::{self, ClaudeAccountState};
use crate::login_dirs;

/// The provider id of the Claude logins: the `provider` part of their quota bucket keys.
const PROVIDER_ID: &str = "claude";

/// The scope of a login's account-wide windows.
const ALL_MODELS: &str = "*";

/// The Claude Code logins, read from the state the Claude backend shares with its Auto reading and its pool.
pub struct ClaudeAccounts {
  state: Arc<ClaudeAccountState>,
}

impl ClaudeAccounts {
  pub fn new(state: Arc<ClaudeAccountState>) -> Self {
    Self { state }
  }
}

/// The bucket of one login's quota at one scope.
pub(crate) fn account_bucket(login: &str, scope: &str) -> QuotaBucketKey {
  QuotaBucketKey::Account { provider: PROVIDER_ID.to_string(), account: login.to_string(), scope: scope.to_string() }
}

/// A window's scope: the lower-cased display name of its model family (`Opus` is `opus`), or `*` for the whole login.
fn window_scope(window: &Value) -> String {
  window
    .get(PANEL_SCOPE_LABEL)
    .and_then(Value::as_str)
    .filter(|label| !label.is_empty())
    .map_or_else(|| ALL_MODELS.to_string(), str::to_lowercase)
}

impl AccountProvider for ClaudeAccounts {
  fn provider_id(&self) -> &'static str {
    PROVIDER_ID
  }

  fn accounts_for_option(
    &self,
    cfg: &CharlieBotConfig,
    _option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    Ok(
      claude_accounts::pool(cfg)?
        .into_iter()
        .map(|account| ProviderAccount { label: account.label, config_dir: Some(PathBuf::from(account.config_dir)) })
        .collect(),
    )
  }

  /// A login constrains an option through its account-wide bucket and its model family's bucket. An option with no
  /// login is held by its own bucket.
  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let Some(label) = label else { return Ok(option_bucket(option)) };
    let mut buckets = vec![account_bucket(label, ALL_MODELS)];
    let family = model_id::family(Some(option.model.as_str()));
    if !family.is_empty() {
      buckets.push(account_bucket(label, &family));
    }
    Ok(buckets)
  }

  /// The login's windows as its panel last sampled them, with every family's windows. `None` before the login is read.
  fn read_usage(
    &self,
    cfg: &CharlieBotConfig,
    _option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let panel = claude_accounts::observations(&self.state, label);
    let event = claude_accounts::event_reading(&self.state, label);
    let mut windows = match &panel {
      Some((sampled_at, panel_windows)) => quota_windows(panel_windows, *sampled_at, now, window_scope)?,
      None => Vec::new(),
    };
    // A streamed observation newer than the panel's sample states the five-hour window before the panel samples it.
    if let Some(event) = &event
      && let Some(five_hour) = event.five_hour
      && panel.as_ref().is_none_or(|(sampled_at, _)| event.at > *sampled_at)
    {
      let streamed = windows
        .iter_mut()
        .find(|window| window.window_minutes == Some(FIVE_HOUR_WINDOW_MINUTES) && window.scope == ALL_MODELS);
      match streamed {
        Some(window) => window.utilization = five_hour,
        None => windows.push(QuotaWindowReading {
          utilization: five_hour,
          resets_at: None,
          window_minutes: Some(FIVE_HOUR_WINDOW_MINUTES),
          scope: ALL_MODELS.to_string(),
        }),
      }
    }
    let sampled_at =
      panel.as_ref().map(|(sampled_at, _)| *sampled_at).into_iter().chain(event.as_ref().map(|event| event.at)).max();
    let last_event_at = event.as_ref().map(|event| event.at);
    let account = claude_accounts::account_by_label(cfg, Some(label))?
      .ok_or_else(|| anyhow!("login {label:?} is not in accounts.claude"))?;
    let token_ttl_seconds = claude_accounts::oauth_with_access_token(&account)
      .and_then(|oauth| claude_accounts::token_expiry(&oauth).ok())
      .map(|expires_at| expires_at.into_inner().unix_timestamp() - now.into_inner().unix_timestamp());
    Ok(Some(AccountUsageReading {
      sampled_at,
      windows,
      last_event_at,
      credentials_present: claude_accounts::credentials_present(&account),
      token_ttl_seconds,
    }))
  }

  /// A run moves to another login of the same option without a new process unless it is a fixed-credential run.
  fn can_hot_relay(&self, _option: &BackendOption, keyed: bool) -> bool {
    !keyed
  }

  /// The login's five-hour window takes the herd reservation.
  fn reserves_five_hour_headroom(&self) -> bool {
    true
  }

  fn account_env(&self, cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    let account = claude_accounts::account_by_label(cfg, Some(label))?
      .ok_or_else(|| anyhow!("account {label:?} is not in accounts.claude"))?;
    Ok(Env::from([(login_dirs::CLAUDE_CONFIG_DIR_ENV.to_string(), account.config_dir)]))
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_registry::Registry;
  use serde_json::json;

  use super::*;

  /// A config with a `fable` option (family `fable`) and a `haiku` option, over the given `accounts:` text.
  fn config(accounts_yaml: &str) -> CharlieBotConfig {
    let mut registry = Registry::new();
    registry.register_package("backends.claude_code", crate::register).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("config.yaml"),
      format!(
        "backends:\n  options:\n    - {{id: fable, label: Fable, type: cc-claude, model: claude-fable-5-1}}\n    - {{id: haiku, label: Haiku, type: cc-claude, model: claude-haiku-5-5}}\naccounts:\n{accounts_yaml}"
      ),
    )
    .unwrap();
    registry.load_config(home.path()).unwrap()
  }

  fn provider() -> (ClaudeAccounts, Arc<ClaudeAccountState>) {
    let state = Arc::new(ClaudeAccountState::new());
    (ClaudeAccounts::new(Arc::clone(&state)), state)
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  fn accounts_yaml(main_dir: &Path, ext_dir: &Path) -> String {
    format!(
      "  claude:\n    - {{label: main, config_dir: '{}'}}\n    - {{label: ext-1, config_dir: '{}'}}\n",
      main_dir.display(),
      ext_dir.display()
    )
  }

  #[test]
  fn every_login_of_accounts_claude_expands_under_its_own_config_dir() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, _) = provider();
    let option = cfg.get_backend_option("fable").unwrap();
    let accounts = provider.accounts_for_option(&cfg, option).unwrap();
    assert_eq!(
      accounts,
      [
        ProviderAccount { label: "main".into(), config_dir: Some(main.path().to_path_buf()) },
        ProviderAccount { label: "ext-1".into(), config_dir: Some(ext.path().to_path_buf()) },
      ]
    );
  }

  #[test]
  fn a_login_draws_on_its_account_bucket_and_its_family_bucket_and_an_option_without_a_login_on_its_own() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, _) = provider();
    let fable = cfg.get_backend_option("fable").unwrap();
    assert_eq!(
      provider.quota_buckets(&cfg, fable, Some("main")).unwrap(),
      [
        QuotaBucketKey::Account { provider: "claude".into(), account: "main".into(), scope: "*".into() },
        QuotaBucketKey::Account { provider: "claude".into(), account: "main".into(), scope: "fable".into() },
      ]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, fable, None).unwrap(),
      [QuotaBucketKey::Option { option_id: "fable".into() }]
    );
  }

  #[test]
  fn a_reading_keeps_the_account_wide_and_family_windows_and_drops_the_reset_ones() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, state) = provider();
    // The five-hour window reset at 09:30, after its 09:00 sample and before the 10:05 read.
    claude_accounts::observe_usage_panel(
      &state,
      "main",
      &json!({
        "fetched_at": "2026-12-04T09:00:00Z",
        "windows": [
          {"utilization": 40.0, "window_minutes": 300, "resets_at": "2026-12-04T09:30:00Z"},
          {"utilization": 20.0, "window_minutes": 10080, "resets_at": "2026-12-10T00:00:00Z"},
          {"utilization": 60.0, "window_minutes": 10080, "scope_label": "Opus", "resets_at": "2026-12-10T00:00:00Z"},
        ]
      }),
    );
    let fable = cfg.get_backend_option("fable").unwrap();
    let reading = provider.read_usage(&cfg, fable, "main", at("2026-12-04T10:05:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-12-04T09:00:00Z")));
    let scopes =
      reading.windows.iter().map(|window| (window.scope.as_str(), window.window_minutes)).collect::<Vec<_>>();
    assert_eq!(scopes, [("*", Some(10080)), ("opus", Some(10080))]);
    assert!((reading.windows[1].utilization - 0.60).abs() < 1e-12);
    assert!(!reading.credentials_present, "the login directory holds no credentials");
    assert_eq!(reading.token_ttl_seconds, None);
    assert_eq!(reading.last_event_at, None);
  }

  #[test]
  fn a_login_with_no_panel_reading_has_no_usage_reading_and_an_unknown_login_fails() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, state) = provider();
    let fable = cfg.get_backend_option("fable").unwrap();
    let now = at("2026-12-04T10:05:00Z");
    let unread = provider.read_usage(&cfg, fable, "main", now).unwrap().unwrap();
    assert_eq!(unread.sampled_at, None, "an unread login has no sample");
    assert!(unread.windows.is_empty(), "an unread login has no windows");

    claude_accounts::observe_usage_panel(
      &state,
      "ghost",
      &json!({"fetched_at": "2026-12-04T10:00:00Z", "windows": []}),
    );
    let error = provider.read_usage(&cfg, fable, "ghost", now).unwrap_err();
    assert!(error.to_string().contains("not in accounts.claude"), "{error}");
  }

  #[test]
  fn the_claude_provider_hot_relays_only_unkeyed_runs_and_reserves_its_five_hour_headroom() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, _) = provider();
    let fable = cfg.get_backend_option("fable").unwrap();
    assert!(provider.can_hot_relay(fable, false));
    assert!(!provider.can_hot_relay(fable, true));
    assert!(provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "claude");
  }

  #[test]
  fn the_account_environment_names_the_login_config_dir() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, _) = provider();
    let env = provider.account_env(&cfg, "ext-1").unwrap();
    assert_eq!(env[login_dirs::CLAUDE_CONFIG_DIR_ENV], ext.path().display().to_string());
    assert!(provider.account_env(&cfg, "missing").is_err());
  }
}
