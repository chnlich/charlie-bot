//! The Codex logins as an account provider. A subscription option, or an unmarked option with plan data in its login's
//! rollouts, runs under its login: the `accounts.codex` entry it names, else `main`.
//!
//! The reading scans those files on the host and makes no request, and the provider starts no polling loop.

use std::path::{Path, PathBuf};

use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::home::CODEX_HOME_ENV;
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{
  ALL_MODELS, AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_services::backend::Env;

use crate::drivers::codex::logins::{self, Login};
use crate::drivers::codex::rollout::CODEX_SESSIONS_DIR_NAME;
use crate::drivers::codex::usage_quota;

/// The login file whose presence says an `accounts.codex` login is signed in. Only its existence is checked.
const AUTH_FILE_NAME: &str = "auth.json";

/// The account provider over the default home and the `accounts.codex` entries.
pub struct CodexAccounts {
  default_home: PathBuf,
}

impl CodexAccounts {
  pub fn new(default_home: PathBuf) -> Self {
    Self { default_home }
  }

  /// Whether `option` runs under `login` at `now`. An unmarked option uses the plan account when a local rollout
  /// of that login proves that the plan is present.
  fn draws_on_login(
    option: &BackendOption,
    login: &Login,
    now: UtcDateTime,
  ) -> anyhow::Result<bool> {
    match option.billing {
      Some(PoolBilling::Subscription) => Ok(true),
      Some(PoolBilling::Payg) => Ok(false),
      None => Ok(usage_quota::plan_windows(&sessions_of(&login.home), now)?.is_some()),
    }
  }

  /// The login `option` runs on, refused when `label` names another one.
  fn login_labeled(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
  ) -> anyhow::Result<Login> {
    let login = logins::option_login(cfg, option, &self.default_home)?;
    if login.label != label {
      anyhow::bail!("backend {:?} runs on the login {:?}; got {label:?}", option.id, login.label);
    }
    Ok(login)
  }
}

fn sessions_of(home: &Path) -> PathBuf {
  home.join(CODEX_SESSIONS_DIR_NAME)
}

impl AccountProvider for CodexAccounts {
  fn provider_id(&self) -> &'static str {
    "codex"
  }

  fn accounts_for_option(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    let login = logins::option_login(cfg, option, &self.default_home)?;
    if !Self::draws_on_login(option, &login, UtcDateTime::now())? {
      return Ok(Vec::new());
    }
    let config_dir = (!login.is_default()).then_some(login.home);
    Ok(vec![ProviderAccount { label: login.label, config_dir }])
  }

  fn quota_buckets(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let Some(label) = label else { return Ok(option_bucket(option)) };
    let login = self.login_labeled(cfg, option, label)?;
    if !Self::draws_on_login(option, &login, UtcDateTime::now())? {
      return Ok(option_bucket(option));
    }
    Ok(vec![QuotaBucketKey::Account {
      provider: self.provider_id().to_string(),
      account: login.label,
      scope: ALL_MODELS.to_string(),
    }])
  }

  fn read_usage(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let login = self.login_labeled(cfg, option, label)?;
    if option.billing == Some(PoolBilling::Payg) {
      return Ok(None);
    }
    // The default login is read only through its rollouts; a listed login is absent without its login file.
    let credentials_present = login.is_default() || login.home.join(AUTH_FILE_NAME).is_file();
    let plan = usage_quota::plan_windows(&sessions_of(&login.home), now)?;
    let reading = match plan {
      Some((windows, sampled)) => AccountUsageReading {
        sampled_at: Some(sampled),
        windows: quota_windows(&windows, sampled, now, |_| ALL_MODELS.to_string())?,
        last_event_at: None,
        credentials_present,
        token_ttl_seconds: None,
      },
      None if login.is_default() => return Ok(None),
      None => AccountUsageReading {
        sampled_at: None,
        windows: Vec::new(),
        last_event_at: None,
        credentials_present,
        token_ttl_seconds: None,
      },
    };
    Ok(Some(reading))
  }

  fn account_env(&self, cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    let login = logins::all(cfg, &self.default_home)
      .into_iter()
      .find(|login| login.label == label)
      .ok_or_else(|| anyhow::anyhow!("account {label:?} is not in accounts.codex"))?;
    if login.is_default() {
      return Ok(Env::new());
    }
    let home = login.home.into_os_string().into_string().map_err(|home| {
      anyhow::anyhow!("the Codex home of login {label:?} is not valid Unicode: {home:?}")
    })?;
    Ok(Env::from([(CODEX_HOME_ENV.to_string(), home)]))
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
  use charliebot_core::test_support::synthetic_config;
  use charliebot_services::usage::WEEKLY_WINDOW_MINUTES;
  use serde_json::{Value, json};

  use super::*;
  use crate::drivers::codex::rollout::CODEX_SESSIONS_DIR_NAME;
  use crate::shared::test_support::at;
  use crate::shared::test_support::backend_option;

  fn option(id: &str, billing: Option<PoolBilling>) -> BackendOption {
    backend_option(id, "codex", "gpt-synthetic", billing)
  }

  fn cfg() -> CharlieBotConfig {
    synthetic_config("/synthetic/home")
  }

  fn epoch(iso: &str) -> f64 {
    at(iso).into_inner().unix_timestamp() as f64
  }

  fn plan_event(primary: (f64, i64, f64), secondary: (f64, i64, f64)) -> Value {
    json!({
      "timestamp": "2026-10-18T11:59:00Z",
      "type": "event_msg",
      "payload": {
        "type": "token_count",
        "rate_limits": {
          "limit_id": "codex",
          "primary": {"used_percent": primary.0, "window_minutes": primary.1, "resets_at": primary.2},
          "secondary": {"used_percent": secondary.0, "window_minutes": secondary.1, "resets_at": secondary.2}
        }
      }
    })
  }

  fn write_rollout(sessions: &Path, event: &Value) {
    let directory = sessions.join("2026/10/18");
    std::fs::create_dir_all(&directory).unwrap();
    let path =
      directory.join("rollout-2026-10-18T11-59-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl");
    std::fs::write(path, format!("{event}\n")).unwrap();
  }

  #[test]
  fn a_subscription_option_runs_under_main_and_unmarked_options_need_plan_data() {
    let provider = CodexAccounts::new(PathBuf::from("/synthetic/codex"));
    let cfg = cfg();
    assert_eq!(
      provider.accounts_for_option(&cfg, &option("sub", Some(PoolBilling::Subscription))).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert!(
      provider
        .accounts_for_option(&cfg, &option("payg", Some(PoolBilling::Payg)))
        .unwrap()
        .is_empty()
    );
    assert!(provider.accounts_for_option(&cfg, &option("unset", None)).unwrap().is_empty());
    assert_eq!(
      provider.quota_buckets(&cfg, &option("unset", None), Some("main")).unwrap(),
      [QuotaBucketKey::Option { option_id: "unset".into() }]
    );
    assert_eq!(
      provider
        .read_usage(&cfg, &option("unset", None), "main", at("2026-10-18T12:00:00Z"))
        .unwrap(),
      None
    );
  }

  #[test]
  fn an_unmarked_option_uses_the_main_plan_account_when_a_rollout_has_plan_data() {
    let root = tempfile::tempdir().unwrap();
    let sessions = root.path().join(CODEX_SESSIONS_DIR_NAME);
    write_rollout(
      &sessions,
      &plan_event(
        (20.0, 300, epoch("2026-10-18T17:00:00Z")),
        (52.0, WEEKLY_WINDOW_MINUTES, epoch("2026-10-25T12:00:00Z")),
      ),
    );
    let provider = CodexAccounts::new(root.path().to_path_buf());
    let cfg = cfg();
    let unmarked = option("unset", None);

    assert_eq!(
      provider.accounts_for_option(&cfg, &unmarked).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, &unmarked, Some("main")).unwrap(),
      [QuotaBucketKey::Account {
        provider: "codex".into(),
        account: "main".into(),
        scope: "*".into()
      }]
    );
    assert!(
      provider.read_usage(&cfg, &unmarked, "main", at("2026-10-18T12:00:00Z")).unwrap().is_some()
    );
  }

  #[test]
  fn the_login_draws_on_the_plan_pool_and_a_payg_option_on_its_own_bucket() {
    let provider = CodexAccounts::new(PathBuf::from("/synthetic/codex"));
    let cfg = cfg();
    let sub = option("sub", Some(PoolBilling::Subscription));
    assert_eq!(
      provider.quota_buckets(&cfg, &sub, Some("main")).unwrap(),
      [QuotaBucketKey::Account {
        provider: "codex".into(),
        account: "main".into(),
        scope: "*".into()
      }]
    );
    let payg = option("payg", Some(PoolBilling::Payg));
    assert_eq!(
      provider.quota_buckets(&cfg, &payg, None).unwrap(),
      [QuotaBucketKey::Option { option_id: "payg".into() }]
    );
  }

  #[test]
  fn the_reading_holds_the_five_hour_and_weekly_plan_windows_from_the_newest_rollout() {
    let root = tempfile::tempdir().unwrap();
    let sessions = root.path().join(CODEX_SESSIONS_DIR_NAME);
    write_rollout(
      &sessions,
      &plan_event(
        (20.0, 300, epoch("2026-10-18T17:00:00Z")),
        (52.0, WEEKLY_WINDOW_MINUTES, epoch("2026-10-25T12:00:00Z")),
      ),
    );
    let provider = CodexAccounts::new(root.path().to_path_buf());
    let sub = option("sub", Some(PoolBilling::Subscription));
    let reading =
      provider.read_usage(&cfg(), &sub, "main", at("2026-10-18T12:00:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-10-18T11:59:00Z")));
    let windows = reading
      .windows
      .iter()
      .map(|window| (window.window_minutes, window.scope.as_str()))
      .collect::<Vec<_>>();
    assert_eq!(windows, [(Some(300), "*"), (Some(10080), "*")]);
    assert!((reading.windows[0].utilization - 0.20).abs() < 1e-12);
    assert!((reading.windows[1].utilization - 0.52).abs() < 1e-12);
    assert_eq!(reading.token_ttl_seconds, None);
  }

  #[test]
  fn a_payg_option_reads_no_usage_and_an_unknown_login_fails() {
    let root = tempfile::tempdir().unwrap();
    let sessions = root.path().join(CODEX_SESSIONS_DIR_NAME);
    write_rollout(
      &sessions,
      &plan_event(
        (20.0, 300, epoch("2026-10-18T17:00:00Z")),
        (52.0, 10080, epoch("2026-10-25T12:00:00Z")),
      ),
    );
    let provider = CodexAccounts::new(root.path().to_path_buf());
    let now = at("2026-10-18T12:00:00Z");
    let payg = option("payg", Some(PoolBilling::Payg));
    assert_eq!(provider.read_usage(&cfg(), &payg, "main", now).unwrap(), None);
    let sub = option("sub", Some(PoolBilling::Subscription));
    assert!(provider.read_usage(&cfg(), &sub, "ext-9", now).is_err());
  }

  #[test]
  fn codex_is_not_hot_relayable_and_takes_no_five_hour_reservation() {
    let provider = CodexAccounts::new(PathBuf::from("/synthetic/codex"));
    let sub = option("sub", Some(PoolBilling::Subscription));
    assert!(!provider.can_hot_relay(&sub, false));
    assert!(!provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "codex");
  }
}
