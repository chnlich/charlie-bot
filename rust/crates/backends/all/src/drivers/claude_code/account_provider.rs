//! The Claude Code logins as account providers. Each `cc-claude` option is a slot of the one login it names (`account`).
//!
//! A login's usage comes from the observations the pool already keeps: the usage panel's windows and the live
//! `rate_limit_event` stream. The provider starts no polling of its own.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::anyhow;
use charliebot_core::backend_types;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::model_id;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{
  ALL_MODELS, AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_services::backend::Env;
use charliebot_services::usage::PANEL_SCOPE_LABEL;
use charliebot_store::metadata::SessionMetadata;
use serde_json::Value;

use crate::drivers::claude_code::claude_accounts::{self, ClaudeAccountState};
use crate::drivers::claude_code::claude_metadata;
use crate::drivers::claude_code::{login_dirs, options};

/// The config check that pins each `cc-claude` option to one login. With `accounts.claude` listing logins, every
/// option names one of them; with none listed, no option names one. The error names the option id and the label.
pub fn check_option_accounts(cfg: &CharlieBotConfig) -> Result<(), String> {
  let logins = cfg.accounts.claude.iter().map(|account| account.label.as_str()).collect::<Vec<_>>();
  let claude_options =
    cfg.backends.options.iter().filter(|option| option.backend_type == backend_types::CC_CLAUDE);
  for option in claude_options {
    let label = options::account(&option.type_fields)?;
    match (label, logins.is_empty()) {
      (None, false) => {
        return Err(format!(
          "backends.options: backend {:?} names no account; a cc-claude option names one of accounts.claude: {}",
          option.id,
          logins.join(", ")
        ));
      }
      (Some(label), true) => {
        return Err(format!(
          "backends.options: backend {:?} names account {label:?}, but accounts.claude lists no login",
          option.id
        ));
      }
      (Some(label), false) if !logins.contains(&label.as_str()) => {
        return Err(format!(
          "backends.options: backend {:?} names account {label:?}, which accounts.claude does not list",
          option.id
        ));
      }
      (None, true) | (Some(_), false) => {}
    }
  }
  Ok(())
}

/// The provider id of the Claude logins: the `provider` part of their quota bucket keys. The usage reader names the
/// same provider in its panel and its logs, so it reads this constant too.
pub(crate) const PROVIDER_ID: &str = "claude";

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
  QuotaBucketKey::Account {
    provider: PROVIDER_ID.to_string(),
    account: login.to_string(),
    scope: scope.to_string(),
  }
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

  fn recorded_label(&self, meta: &SessionMetadata) -> Option<String> {
    claude_metadata::account_of(meta)
  }

  /// The option's one login, the `account` it names. An option with no login (no `accounts.claude`) lists none.
  fn accounts_for_option(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    let Some(label) = options::account(&option.type_fields).map_err(|message| anyhow!(message))?
    else {
      return Ok(Vec::new());
    };
    let account = claude_accounts::account_by_label(cfg, Some(&label))?.ok_or_else(|| {
      anyhow!(
        "backend {:?} names account {label:?}, which accounts.claude does not list",
        option.id
      )
    })?;
    Ok(vec![ProviderAccount { label, config_dir: Some(PathBuf::from(account.config_dir)) }])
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

  /// The login's newest panel and streamed windows, with family scopes and resets. `None` before the login is read.
  fn read_usage(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let panel = claude_accounts::observations(&self.state, label);
    let event = claude_accounts::event_reading(&self.state, label);
    // A model family reads the account-wide windows and its own family windows. A sibling family's window is another
    // bucket of the login, so it neither reads nor constrains this option.
    let family = model_id::family(Some(option.model.as_str()));
    let of_family = |scope: &str| {
      scope.is_empty()
        || scope == ALL_MODELS
        || claude_accounts::family_scope_matches(scope, &family)
    };
    let mut windows = match &panel {
      Some((sampled_at, panel_windows)) => {
        quota_windows(panel_windows, *sampled_at, now, window_scope)?
      }
      None => Vec::new(),
    };
    windows.retain(|window| of_family(&window.scope));
    // A streamed observation newer than the panel's sample states its windows before the panel samples them.
    if let Some(event) = &event
      && panel.as_ref().is_none_or(|(sampled_at, _)| event.at > *sampled_at)
    {
      for streamed in event.windows.iter().filter(|streamed| of_family(&streamed.scope)) {
        match windows.iter_mut().find(|window| {
          window.window_minutes == streamed.window_minutes && window.scope == streamed.scope
        }) {
          Some(window) => {
            window.utilization = streamed.utilization;
            // The event states a reset for the window it names; another window keeps the panel's reset, so a near-full
            // window is not read as healthy for want of a reset.
            if streamed.resets_at.is_some() {
              window.resets_at = streamed.resets_at;
            }
          }
          None => windows.push(streamed.clone()),
        }
      }
    }
    let sampled_at = panel
      .as_ref()
      .map(|(sampled_at, _)| *sampled_at)
      .into_iter()
      .chain(event.as_ref().map(|event| event.at))
      .max();
    let last_event_at = event.as_ref().map(|event| event.at);
    let account = claude_accounts::account_by_label(cfg, Some(label))?
      .ok_or_else(|| anyhow!("login {label:?} is not in accounts.claude"))?;
    let token_ttl_seconds = claude_accounts::oauth_with_access_token(&account)
      .and_then(|oauth| claude_accounts::token_expiry(&oauth).ok())
      .map(|expires_at| {
        expires_at.into_inner().unix_timestamp() - now.into_inner().unix_timestamp()
      });
    Ok(Some(AccountUsageReading {
      sampled_at,
      windows,
      last_event_at,
      credentials_present: claude_accounts::credentials_present(&account),
      token_ttl_seconds,
    }))
  }

  /// An option names one login, so a run cannot move to another login of that option.
  fn can_hot_relay(&self, _option: &BackendOption, _keyed: bool) -> bool {
    false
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

  use charliebot_agents::slot_scoring::Tier;
  use charliebot_agents::slot_selector::SelectionContext;
  use charliebot_core::config::ConfigError;
  use charliebot_core::slot::Slot;
  use charliebot_services::RuntimeHooks;
  use serde_json::json;

  use super::*;
  use crate::shared::test_support::at;

  /// Loads a config with `options` as its `backends.options` entries and `accounts_yaml` as its `accounts:` section.
  fn load(options: &str, accounts_yaml: &str) -> Result<CharlieBotConfig, ConfigError> {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("backends.claude_code", |hooks| {
        crate::drivers::claude_code::register(hooks).map(|_| ())
      })
      .unwrap();
    let home = tempfile::tempdir().unwrap();
    let accounts =
      if accounts_yaml.is_empty() { String::new() } else { format!("accounts:\n{accounts_yaml}") };
    std::fs::write(
      home.path().join("config.yaml"),
      format!("backends:\n  options:\n{options}{accounts}"),
    )
    .unwrap();
    registry.load_config(home.path())
  }

  /// A `fable` option (family `fable`) on login `main` and a `haiku` option on login `ext-1`.
  const TWO_OPTIONS: &str = concat!(
    "    - {id: fable, label: Fable, type: cc-claude, model: claude-fable-5-1, account: main}\n",
    "    - {id: haiku, label: Haiku, type: cc-claude, model: claude-haiku-5-5, account: ext-1}\n",
  );

  /// A config with `TWO_OPTIONS` over the given `accounts:` text.
  fn config(accounts_yaml: &str) -> CharlieBotConfig {
    load(TWO_OPTIONS, accounts_yaml).unwrap()
  }

  fn provider() -> (ClaudeAccounts, Arc<ClaudeAccountState>) {
    let state = Arc::new(ClaudeAccountState::new());
    (ClaudeAccounts::new(Arc::clone(&state)), state)
  }

  fn accounts_yaml(main_dir: &Path, ext_dir: &Path) -> String {
    format!(
      "  claude:\n    - {{label: main, config_dir: '{}'}}\n    - {{label: ext-1, config_dir: '{}'}}\n",
      main_dir.display(),
      ext_dir.display()
    )
  }

  #[test]
  fn an_option_expands_to_exactly_the_login_it_names() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, _) = provider();
    let fable = cfg.get_backend_option("fable").unwrap();
    assert_eq!(
      provider.accounts_for_option(&cfg, fable).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: Some(main.path().to_path_buf()) }]
    );
    let haiku = cfg.get_backend_option("haiku").unwrap();
    assert_eq!(
      provider.accounts_for_option(&cfg, haiku).unwrap(),
      [ProviderAccount { label: "ext-1".into(), config_dir: Some(ext.path().to_path_buf()) }]
    );
  }

  #[test]
  fn a_cc_claude_option_without_an_account_fails_the_config_check_by_its_id() {
    let options = "    - {id: fable, label: Fable, type: cc-claude, model: claude-fable-5-1}\n";
    let error =
      load(options, "  claude:\n    - {label: main, config_dir: /synthetic/main}\n").unwrap_err();
    assert!(error.0.contains("\"fable\"") && error.0.contains("names no account"), "{error}");
    assert!(error.0.contains("main"), "the message names the logins: {error}");
  }

  #[test]
  fn an_account_label_that_accounts_claude_does_not_list_fails_the_config_check_by_its_id() {
    let options =
      "    - {id: fable, label: Fable, type: cc-claude, model: claude-fable-5-1, account: ghost}\n";
    let error =
      load(options, "  claude:\n    - {label: main, config_dir: /synthetic/main}\n").unwrap_err();
    assert!(error.0.contains("\"fable\"") && error.0.contains("\"ghost\""), "{error}");
  }

  #[test]
  fn an_account_fails_the_config_check_when_no_login_is_listed() {
    let options =
      "    - {id: fable, label: Fable, type: cc-claude, model: claude-fable-5-1, account: main}\n";
    let error = load(options, "").unwrap_err();
    assert!(error.0.contains("\"fable\"") && error.0.contains("lists no login"), "{error}");
  }

  #[test]
  fn a_cc_claude_option_with_no_login_listed_carries_no_account() {
    let options = "    - {id: fable, label: Fable, type: cc-claude, model: claude-fable-5-1}\n";
    let cfg = load(options, "").unwrap();
    let (provider, _) = provider();
    let fable = cfg.get_backend_option("fable").unwrap();
    assert!(provider.accounts_for_option(&cfg, fable).unwrap().is_empty());
  }

  #[test]
  fn a_pool_of_single_login_options_passes_the_config_check() {
    let config = "backends:
  pools:
    - {id: pool, label: Pool, rule: rotate, members: [opt-a, opt-b]}
  options:
    - {id: opt-a, label: A, type: cc-claude, model: claude-fable-5-1, account: account-a}
    - {id: opt-b, label: B, type: cc-claude, model: claude-fable-5-1, account: account-b}
accounts:
  claude:
    - {label: account-a, config_dir: /synthetic/a}
    - {label: account-b, config_dir: /synthetic/b}
";
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("backends.claude_code", |hooks| {
        crate::drivers::claude_code::register(hooks).map(|_| ())
      })
      .unwrap();
    let cfg = registry.load_config(home.path()).unwrap();
    assert_eq!(cfg.backends.pool("pool").unwrap().members.len(), 2);
  }

  #[test]
  fn a_login_draws_on_its_account_bucket_and_its_family_bucket_and_an_option_without_a_login_on_its_own()
   {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, _) = provider();
    let fable = cfg.get_backend_option("fable").unwrap();
    assert_eq!(
      provider.quota_buckets(&cfg, fable, Some("main")).unwrap(),
      [
        QuotaBucketKey::Account {
          provider: "claude".into(),
          account: "main".into(),
          scope: "*".into()
        },
        QuotaBucketKey::Account {
          provider: "claude".into(),
          account: "main".into(),
          scope: "fable".into()
        },
      ]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, fable, None).unwrap(),
      [QuotaBucketKey::Option { option_id: "fable".into() }]
    );
  }

  #[test]
  fn a_fable_reading_keeps_the_account_wide_windows_and_drops_the_reset_and_opus_ones() {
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
    let reading =
      provider.read_usage(&cfg, fable, "main", at("2026-12-04T10:05:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-12-04T09:00:00Z")));
    let scopes = reading
      .windows
      .iter()
      .map(|window| (window.scope.as_str(), window.window_minutes))
      .collect::<Vec<_>>();
    // Fable ignores the Opus window, and the five-hour window passed its reset.
    assert_eq!(scopes, [("*", Some(10080))]);
    assert!((reading.windows[0].utilization - 0.20).abs() < 1e-12);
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
  fn a_streamed_window_that_states_no_reset_keeps_the_panels_reset() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, state) = provider();
    let now = at("2026-12-04T10:05:00Z");
    let five_hour_reset = at("2026-12-04T12:00:00Z");
    claude_accounts::observe_usage_panel(
      &state,
      "main",
      &json!({
        "fetched_at": "2026-12-04T10:00:00Z",
        "windows": [
          {"utilization": 95.0, "window_minutes": 300, "resets_at": "2026-12-04T12:00:00Z"},
          {"utilization": 40.0, "window_minutes": 10080, "resets_at": "2026-12-04T13:00:00Z"},
        ]
      }),
    );
    // The newer event names the weekly window's reset, so its five-hour window states no reset of its own.
    claude_accounts::observe_rate_limit(
      &state,
      "main",
      &json!({
        "rateLimitType": "seven_day",
        "resetsAt": at("2026-12-04T13:00:00Z").into_inner().unix_timestamp() as f64,
        "unifiedWindows": {
          "five_hour": {"utilization": 0.95},
          "seven_day": {"utilization": 0.40}
        }
      }),
      Some(now),
    );

    let fable = cfg.get_backend_option("fable").unwrap();
    let reading = provider.read_usage(&cfg, fable, "main", now).unwrap().unwrap();
    let five_hour =
      reading.windows.iter().find(|window| window.window_minutes == Some(300)).unwrap();
    assert_eq!(five_hour.utilization, 0.95);
    assert_eq!(
      five_hour.resets_at,
      Some(five_hour_reset),
      "the panel's reset survives a streamed window that states none"
    );
    assert_eq!(
      charliebot_agents::slot_scoring::headroom(Some(&reading), 0.0).tier(now),
      Tier::NearFull,
      "a near-full five-hour window stays near full"
    );
  }

  #[test]
  fn a_cold_streamed_event_keeps_the_fable_windows_and_classifies_its_weekly_tier() {
    let root = tempfile::tempdir().unwrap();
    let main = root.path().join("main");
    let ext = root.path().join("ext-1");
    for directory in [&main, &ext] {
      std::fs::create_dir_all(directory).unwrap();
      std::fs::write(
        directory.join(login_dirs::CREDENTIALS_FILE),
        r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
      )
      .unwrap();
    }
    let accounts = [("main", main.as_path()), ("ext-1", ext.as_path())];
    let fixture = crate::drivers::claude_code::test_support::pool_fixture(
      &root.path().join("home"),
      &crate::drivers::claude_code::test_support::claude_config(&accounts),
    )
    .unwrap();
    let option = &fixture.cfg.backends.options[0];
    let now = at("2026-12-04T10:05:00Z");
    let weekly_reset = at("2026-12-04T12:00:00Z");
    let extra_reset = at("2026-12-04T13:00:00Z");
    claude_accounts::observe_rate_limit(
      &fixture.state,
      "main",
      &json!({
        "rateLimitType": "seven_day",
        "resetsAt": weekly_reset.into_inner().unix_timestamp() as f64,
        "unifiedWindows": {
          "five_hour": {"utilization": 0.20},
          "seven_day": {"utilization": 0.98},
          "opus_daily": {
            "utilization": 0.40,
            "window_minutes": 1440,
            "scope_label": "Opus",
            "resetsAt": extra_reset.into_inner().unix_timestamp() as f64
          }
        }
      }),
      Some(now),
    );

    let provider = ClaudeAccounts::new(Arc::clone(&fixture.state));
    let usage = provider.read_usage(&fixture.cfg, option, "main", now).unwrap().unwrap();
    // Fable keeps the account-wide windows and drops the Opus one the event also states.
    assert_eq!(usage.windows.len(), 2);
    assert!(usage.windows.iter().all(|window| window.scope != "opus"));
    let five_hour = usage.windows.iter().find(|window| window.window_minutes == Some(300)).unwrap();
    assert_eq!(five_hour.utilization, 0.20);
    let seven_day =
      usage.windows.iter().find(|window| window.window_minutes == Some(10_080)).unwrap();
    assert_eq!(seven_day.utilization, 0.98);
    assert_eq!(seven_day.resets_at, Some(weekly_reset));

    let selector = fixture.pool.selector(&fixture.cfg);
    let mut context = SelectionContext::new(now);
    context
      .excluded_slots
      .push(Slot { option_id: option.id.clone(), account_label: Some("ext-1".to_string()) });
    let choice = selector.peek(&option.id, &context).unwrap().choice.unwrap();
    assert_eq!(choice.slot.account_label.as_deref(), Some("main"));
    assert_eq!(choice.tier, Tier::NearFull);
  }

  #[test]
  fn the_claude_provider_does_not_hot_relay_and_reserves_its_five_hour_headroom() {
    let (main, ext) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = config(&accounts_yaml(main.path(), ext.path()));
    let (provider, _) = provider();
    let fable = cfg.get_backend_option("fable").unwrap();
    assert!(!provider.can_hot_relay(fable, false));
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
