//! The Antigravity logins as an account provider. A `billing: subscription` option runs under one login: the default
//! `~/.gemini` when the option names no `account`, else the `accounts.antigravity` entry it names. Each model's quota
//! is the quota of its group in the last successful `agy usage` response of that login.
//!
//! The provider reads the usage state's stored readings and starts no `agy` process of its own.

use std::sync::Arc;

use anyhow::bail;
use charliebot_agents::cli_base::CliHost;
use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_services::backend::Env;

use super::logins::{self, Login};
use super::options::TYPE_NAME;
use super::usage_quota::{AntigravityQuotaStates, model_reading};

/// The provider id the quota buckets carry.
const PROVIDER_ID: &str = TYPE_NAME;

/// The Antigravity logins' account provider, over the usage states the quota source and the CLI reading share.
pub struct AntigravityAccounts {
  host: CliHost,
  states: Arc<AntigravityQuotaStates>,
}

impl AntigravityAccounts {
  pub fn new(host: CliHost, states: Arc<AntigravityQuotaStates>) -> Self {
    Self { host, states }
  }

  /// The login `option` runs on, refused when `label` names another one.
  fn login_labeled(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
  ) -> anyhow::Result<Login> {
    let login = logins::option_login(cfg, option, &logins::default_home(&self.host))?;
    if login.label != label {
      bail!("backend {:?} runs on the login {:?}; got {label:?}", option.id, login.label);
    }
    Ok(login)
  }
}

/// Whether `option` draws on a login's subscription quota.
fn draws_on_login(option: &BackendOption) -> bool {
  option.billing == Some(PoolBilling::Subscription)
}

impl AccountProvider for AntigravityAccounts {
  fn provider_id(&self) -> &'static str {
    PROVIDER_ID
  }

  fn accounts_for_option(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if !draws_on_login(option) {
      return Ok(Vec::new());
    }
    let login = logins::option_login(cfg, option, &logins::default_home(&self.host))?;
    Ok(vec![ProviderAccount {
      label: login.label.clone(),
      config_dir: (!login.is_default()).then(|| login.gemini_dir.clone()),
    }])
  }

  fn quota_buckets(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let Some(label) = label else { return Ok(option_bucket(option)) };
    let login = self.login_labeled(cfg, option, label)?;
    match model_reading(&self.states, &login, option) {
      None => Ok(option_bucket(option)),
      Some(reading) => Ok(vec![QuotaBucketKey::Account {
        provider: PROVIDER_ID.to_string(),
        account: label.to_string(),
        scope: reading.group,
      }]),
    }
  }

  fn read_usage(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let login = self.login_labeled(cfg, option, label)?;
    if !draws_on_login(option) {
      return Ok(None);
    }
    let reading = model_reading(&self.states, &login, option);
    let credentials_present = login.is_default() || login.token_path().is_file();
    let Some(reading) = reading else {
      // The default login reads nothing until its first poll, as before. An extra login reports its credentials
      // state at once, so the selector can skip one that was never signed in.
      return Ok((!login.is_default()).then_some(AccountUsageReading {
        sampled_at: None,
        windows: Vec::new(),
        last_event_at: None,
        credentials_present,
        token_ttl_seconds: None,
      }));
    };
    let scope = reading.group.clone();
    Ok(Some(AccountUsageReading {
      sampled_at: Some(reading.sampled),
      windows: quota_windows(&reading.windows, reading.sampled, now, |_| scope.clone())?,
      last_event_at: None,
      credentials_present,
      token_ttl_seconds: None,
    }))
  }

  /// A run under `label` launches `agy acp --gemini-dir <dir>`; the login needs no environment of its own.
  fn account_env(&self, cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    if !logins::all(cfg, logins::default_home(&self.host)).iter().any(|login| login.label == label)
    {
      bail!("no antigravity option of the config runs under login {label:?}");
    }
    Ok(Env::new())
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;
  use std::path::PathBuf;

  use charliebot_core::accounts::{AntigravityAccount, DEFAULT_ACCOUNT_LABEL};
  use charliebot_core::config::{PoolBilling, PoolConfig, PoolMember};
  use charliebot_core::test_support::synthetic_config;
  use charliebot_services::usage::WEEKLY_WINDOW_MINUTES;
  use serde_json::{Map, json};
  use serde_yaml::Value;

  use super::*;
  use crate::drivers::antigravity::usage_quota::ModelReading;
  use crate::shared::test_support::{at, backend_option};

  const HOME: &str = "/synthetic/home";

  fn host() -> CliHost {
    CliHost { path: String::new(), home: PathBuf::from(HOME) }
  }

  fn provider() -> AntigravityAccounts {
    AntigravityAccounts::new(host(), Arc::new(AntigravityQuotaStates::default()))
  }

  /// A provider whose `main` login holds one successful response: `model` belongs to the group `group`, whose
  /// five-hour window reset before the read and whose weekly window reset after it.
  fn provider_with_reading(model: &str, group: &str) -> AntigravityAccounts {
    let states = Arc::new(AntigravityQuotaStates::default());
    let sampled = at("2026-12-04T09:00:00Z");
    let windows = vec![
      json!({"utilization": 40.0, "window_minutes": 300, "resets_at": "2026-12-04T09:30:00Z"}),
      json!({"utilization": 25.0, "window_minutes": 10080, "resets_at": "2026-12-10T00:00:00Z"}),
    ];
    let readings = HashMap::from([(
      model.to_string(),
      ModelReading { group: group.to_string(), windows, sampled },
    )]);
    states
      .state(&Login { label: "main".into(), gemini_dir: "/synthetic/home/.gemini".into() })
      .install_reading(Map::new(), readings);
    AntigravityAccounts::new(host(), states)
  }

  fn option(id: &str, model: &str, billing: Option<PoolBilling>) -> BackendOption {
    backend_option(id, TYPE_NAME, model, billing)
  }

  /// An option that runs on the `accounts.antigravity` login `account` names.
  fn option_on(id: &str, model: &str, account: &str) -> BackendOption {
    let mut option = option(id, model, Some(PoolBilling::Subscription));
    option.type_fields.insert(Value::String("account".into()), account.into());
    option
  }

  /// A config whose backend options are `options` and whose `accounts.antigravity` lists `second` at a dir with no
  /// token file.
  fn config_with(options: Vec<BackendOption>) -> CharlieBotConfig {
    let mut cfg = synthetic_config(HOME);
    cfg.backends.options = options;
    cfg.accounts.antigravity = vec![AntigravityAccount {
      label: "second".into(),
      config_dir: "/synthetic/gemini-two".into(),
    }];
    cfg
  }

  #[test]
  fn a_subscription_option_runs_on_the_login_its_account_names() {
    let cfg = config_with(vec![
      option("agy-main", "gemini-pro", Some(PoolBilling::Subscription)),
      option_on("agy-second", "gemini-pro", "second"),
    ]);
    let provider = provider();
    assert_eq!(
      provider.accounts_for_option(&cfg, &cfg.backends.options[0]).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert_eq!(
      provider.accounts_for_option(&cfg, &cfg.backends.options[1]).unwrap(),
      [ProviderAccount {
        label: "second".into(),
        config_dir: Some(PathBuf::from("/synthetic/gemini-two"))
      }]
    );
    let payg = option("agy-payg", "gemini-pro", Some(PoolBilling::Payg));
    assert!(provider.accounts_for_option(&cfg, &payg).unwrap().is_empty());
  }

  #[test]
  fn the_login_draws_on_its_model_group_and_an_unmeasured_model_on_its_own_bucket() {
    let cfg =
      config_with(vec![option("gemini-pro", "gemini-pro", Some(PoolBilling::Subscription))]);
    let sub = cfg.backends.options[0].clone();
    let measured = provider_with_reading("gemini-pro", "Gemini Pro");
    assert_eq!(
      measured.quota_buckets(&cfg, &sub, Some("main")).unwrap(),
      [QuotaBucketKey::Account {
        provider: "antigravity".into(),
        account: "main".into(),
        scope: "Gemini Pro".into()
      }]
    );
    let unmeasured = provider();
    assert_eq!(
      unmeasured.quota_buckets(&cfg, &sub, Some("main")).unwrap(),
      [QuotaBucketKey::Option { option_id: "gemini-pro".into() }]
    );
    assert!(
      unmeasured.quota_buckets(&cfg, &sub, None).unwrap()[0]
        == QuotaBucketKey::Option { option_id: "gemini-pro".into() }
    );
  }

  #[test]
  fn a_label_that_is_not_the_options_login_fails() {
    let cfg = config_with(vec![option("agy", "gemini-pro", Some(PoolBilling::Subscription))]);
    let sub = cfg.backends.options[0].clone();
    assert!(provider().quota_buckets(&cfg, &sub, Some("second")).is_err());
    assert!(provider().read_usage(&cfg, &sub, "second", at("2026-12-04T10:00:00Z")).is_err());
    assert!(provider().account_env(&cfg, "nobody").is_err());
  }

  #[test]
  fn the_reading_keeps_each_group_window_under_the_group_and_drops_the_reset_one() {
    let cfg =
      config_with(vec![option("gemini-pro", "gemini-pro", Some(PoolBilling::Subscription))]);
    let sub = cfg.backends.options[0].clone();
    let provider = provider_with_reading("gemini-pro", "Gemini Pro");
    let reading =
      provider.read_usage(&cfg, &sub, "main", at("2026-12-04T10:00:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-12-04T09:00:00Z")));
    let windows = reading
      .windows
      .iter()
      .map(|window| (window.window_minutes, window.scope.as_str()))
      .collect::<Vec<_>>();
    assert_eq!(
      windows,
      [(Some(WEEKLY_WINDOW_MINUTES as u32), "Gemini Pro")],
      "the five-hour window reset after its sample and is dropped"
    );
    assert!(reading.credentials_present);
  }

  #[test]
  fn an_extra_login_without_a_token_reports_absent_credentials() {
    let cfg = config_with(vec![option_on("agy-second", "gemini-pro", "second")]);
    let sub = cfg.backends.options[0].clone();
    let reading =
      provider().read_usage(&cfg, &sub, "second", at("2026-12-04T10:00:00Z")).unwrap().unwrap();
    assert!(!reading.credentials_present);
    assert!(reading.windows.is_empty());
    assert_eq!(reading.sampled_at, None);
  }

  #[test]
  fn a_non_subscription_option_reads_no_usage() {
    let cfg = config_with(vec![option("agy", "gemini-pro", Some(PoolBilling::Payg))]);
    let payg = cfg.backends.options[0].clone();
    assert_eq!(
      provider().read_usage(&cfg, &payg, "main", at("2026-12-04T10:00:00Z")).unwrap(),
      None
    );
  }

  #[test]
  fn the_default_login_without_a_reading_reads_none() {
    let cfg = config_with(vec![option("agy", "gemini-pro", Some(PoolBilling::Subscription))]);
    let sub = cfg.backends.options[0].clone();
    assert_eq!(
      provider().read_usage(&cfg, &sub, "main", at("2026-12-04T10:00:00Z")).unwrap(),
      None
    );
  }

  #[test]
  fn antigravity_is_not_hot_relayable_and_takes_no_five_hour_reservation() {
    let provider = provider();
    let sub = option("gemini-pro", "gemini-pro", Some(PoolBilling::Subscription));
    assert!(!provider.can_hot_relay(&sub, false));
    assert!(!provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "antigravity");
    assert_eq!(
      provider.account_env(&synthetic_config(HOME), DEFAULT_ACCOUNT_LABEL).unwrap(),
      Env::new()
    );
  }

  /// A pool of a `main` option and a `second` option whose login has no token: the selection takes the `main` slot.
  #[test]
  fn the_selector_skips_a_login_without_credentials() {
    check_selection(false);
  }

  #[test]
  fn the_selector_uses_the_second_login_when_main_is_spent() {
    check_selection(true);
  }

  fn check_selection(spent: bool) {
    use charliebot_agents::quota_ledger::QuotaLedger;
    use charliebot_agents::slot_reservation::ReservationTable;
    use charliebot_agents::slot_selector::{SelectionContext, SlotSelector};
    use charliebot_services::RuntimeHooks;

    let cfg_home = tempfile::tempdir().unwrap();
    let cfg = {
      let mut cfg = config_with(vec![
        option("agy-main", "gemini-pro", Some(PoolBilling::Subscription)),
        option_on("agy-second", "gemini-pro", "second"),
      ]);
      cfg.backends.pools = vec![PoolConfig {
        id: "agy-pool".into(),
        label: "agy-pool".into(),
        members: vec![
          PoolMember { backend: "agy-main".into() },
          PoolMember { backend: "agy-second".into() },
        ],
        visible: true,
      }];
      cfg
    };
    let mut cfg = cfg;
    cfg.accounts.antigravity[0].config_dir = cfg_home.path().to_path_buf();
    let provider = provider();
    if spent {
      use super::super::usage_quota::AntigravityUsageSource;
      use charliebot_services::usage::UsageSourceImpl;
      let source = AntigravityUsageSource::new(host(), provider.states.clone());
      let accounts = source.quota_accounts(&cfg).unwrap();
      let mut buckets = Vec::new();
      for option in &cfg.backends.options {
        let login = logins::option_login(&cfg, option, &logins::default_home(&host())).unwrap();
        if !login.is_default() {
          std::fs::create_dir_all(login.token_path().parent().unwrap()).unwrap();
          std::fs::write(login.token_path(), "").unwrap();
        }
        let utilization = if login.is_default() { 100.0 } else { 10.0 };
        let entry = json!({
          "fetched_at": "2026-12-04T09:59:00Z",
          "windows": [{"window_name": "7d Gemini Models", "window_minutes": 10080,
            "utilization": utilization, "resets_at": "2026-12-08T12:00:00Z"}]
        });
        accounts
          .iter()
          .find(|account| account.label() == login.label)
          .unwrap()
          .restore(entry.as_object().unwrap())
          .unwrap();
        buckets.push(provider.quota_buckets(&cfg, option, Some(&login.label)).unwrap());
      }
      assert_ne!(buckets[0], buckets[1]);
    }
    let mut registry = RuntimeHooks::new();
    registry.account_provider(PROVIDER_ID, Arc::new(provider)).unwrap();
    let selector = SlotSelector::new(
      &cfg,
      Arc::new(registry),
      Arc::new(QuotaLedger::open(cfg_home.path())),
      Arc::new(ReservationTable::new(true)),
    );
    let selection =
      selector.select("agy-pool", &SelectionContext::new(at("2026-12-04T10:00:00Z"))).unwrap();
    let choice = selection.choice.as_ref().expect("a slot is selectable");
    if spent {
      assert_eq!(choice.slot.option_id, "agy-second");
      assert_eq!(choice.slot.account_label.as_deref(), Some("second"));
      return;
    }
    assert_eq!(choice.slot.option_id, "agy-main");
    assert_eq!(choice.slot.account_label.as_deref(), Some("main"));
    assert!(
      selection.skipped.iter().any(|skip| skip.slot.option_id == "agy-second"),
      "{selection:?}"
    );
  }
}
