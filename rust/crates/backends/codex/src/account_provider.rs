//! The Codex login as an account provider. A subscription option, or an unmarked option with plan data in its local
//! rollouts, runs under one login, `main`.
//!
//! The reading scans those files on the host and makes no request, and the provider starts no polling loop.

use std::path::PathBuf;

use anyhow::bail;
use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_registry::backend::Env;
use charliebot_registry::usage::DEFAULT_ACCOUNT_LABEL;

use crate::usage_quota;

/// The provider id of the Codex logins: the `provider` part of their quota bucket keys.
const PROVIDER_ID: &str = "codex";

/// The scope of the plan pool, which every subscription Codex model shares.
const PLAN_SCOPE: &str = "*";

/// The Codex login, read from the rollout files under `sessions_dir`.
pub struct CodexAccounts {
  sessions_dir: PathBuf,
}

impl CodexAccounts {
  pub fn new(sessions_dir: PathBuf) -> Self {
    Self { sessions_dir }
  }

  /// An unmarked option uses the plan account when a local rollout proves that the plan is present.
  fn uses_plan_account(&self, option: &BackendOption, now: UtcDateTime) -> anyhow::Result<bool> {
    match option.billing {
      Some(PoolBilling::Subscription) => Ok(true),
      Some(PoolBilling::Payg) => Ok(false),
      None => Ok(usage_quota::plan_windows(&self.sessions_dir, now)?.is_some()),
    }
  }
}

/// Refuse a login label other than the one login a Codex option has.
fn check_main(label: &str) -> anyhow::Result<()> {
  if label != DEFAULT_ACCOUNT_LABEL {
    bail!("codex has one login, {DEFAULT_ACCOUNT_LABEL:?}; got {label:?}");
  }
  Ok(())
}

impl AccountProvider for CodexAccounts {
  fn provider_id(&self) -> &'static str {
    PROVIDER_ID
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if !self.uses_plan_account(option, UtcDateTime::now())? {
      return Ok(Vec::new());
    }
    Ok(vec![ProviderAccount { label: DEFAULT_ACCOUNT_LABEL.to_string(), config_dir: None }])
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let Some(label) = label else { return Ok(option_bucket(option)) };
    check_main(label)?;
    if !self.uses_plan_account(option, UtcDateTime::now())? {
      return Ok(option_bucket(option));
    }
    Ok(vec![QuotaBucketKey::Account {
      provider: PROVIDER_ID.to_string(),
      account: label.to_string(),
      scope: PLAN_SCOPE.to_string(),
    }])
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    check_main(label)?;
    if option.billing == Some(PoolBilling::Payg) {
      return Ok(None);
    }
    let Some((windows, sampled_at)) = usage_quota::plan_windows(&self.sessions_dir, now)? else { return Ok(None) };
    Ok(Some(AccountUsageReading {
      sampled_at: Some(sampled_at),
      windows: quota_windows(&windows, sampled_at, now, |_| PLAN_SCOPE.to_string())?,
      last_event_at: None,
      // The plan event is in the login's own rollouts, so the login ran on this host. The rollouts hold no credential
      // that could be checked here.
      credentials_present: true,
      token_ttl_seconds: None,
    }))
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    check_main(label)?;
    Ok(Env::new())
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
  use charliebot_core::test_support::synthetic_config;
  use charliebot_registry::usage::WEEKLY_WINDOW_MINUTES;
  use serde_json::{Value, json};

  use super::*;
  use crate::rollout::CODEX_SESSIONS_DIR_NAME;

  fn option(id: &str, billing: Option<PoolBilling>) -> BackendOption {
    BackendOption {
      id: id.to_string(),
      label: id.to_string(),
      model: "gpt-synthetic".to_string(),
      prompt_overlay: None,
      billing,
      backend_type: "codex".to_string(),
      type_fields: Default::default(),
      visible: true,
    }
  }

  fn cfg() -> CharlieBotConfig {
    synthetic_config("/synthetic/home")
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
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
    let path = directory.join("rollout-2026-10-18T11-59-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl");
    std::fs::write(path, format!("{event}\n")).unwrap();
  }

  #[test]
  fn a_subscription_option_runs_under_main_and_unmarked_options_need_plan_data() {
    let provider = CodexAccounts::new(PathBuf::from("/synthetic/sessions"));
    let cfg = cfg();
    assert_eq!(
      provider.accounts_for_option(&cfg, &option("sub", Some(PoolBilling::Subscription))).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert!(provider.accounts_for_option(&cfg, &option("payg", Some(PoolBilling::Payg))).unwrap().is_empty());
    assert!(provider.accounts_for_option(&cfg, &option("unset", None)).unwrap().is_empty());
    assert_eq!(
      provider.quota_buckets(&cfg, &option("unset", None), Some("main")).unwrap(),
      [QuotaBucketKey::Option { option_id: "unset".into() }]
    );
    assert_eq!(provider.read_usage(&cfg, &option("unset", None), "main", at("2026-10-18T12:00:00Z")).unwrap(), None);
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
    let provider = CodexAccounts::new(sessions);
    let cfg = cfg();
    let unmarked = option("unset", None);

    assert_eq!(
      provider.accounts_for_option(&cfg, &unmarked).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, &unmarked, Some("main")).unwrap(),
      [QuotaBucketKey::Account { provider: "codex".into(), account: "main".into(), scope: "*".into() }]
    );
    assert!(provider.read_usage(&cfg, &unmarked, "main", at("2026-10-18T12:00:00Z")).unwrap().is_some());
  }

  #[test]
  fn the_login_draws_on_the_plan_pool_and_a_payg_option_on_its_own_bucket() {
    let provider = CodexAccounts::new(PathBuf::from("/synthetic/sessions"));
    let cfg = cfg();
    let sub = option("sub", Some(PoolBilling::Subscription));
    assert_eq!(
      provider.quota_buckets(&cfg, &sub, Some("main")).unwrap(),
      [QuotaBucketKey::Account { provider: "codex".into(), account: "main".into(), scope: "*".into() }]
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
    let provider = CodexAccounts::new(sessions);
    let sub = option("sub", Some(PoolBilling::Subscription));
    let reading = provider.read_usage(&cfg(), &sub, "main", at("2026-10-18T12:00:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-10-18T11:59:00Z")));
    let windows =
      reading.windows.iter().map(|window| (window.window_minutes, window.scope.as_str())).collect::<Vec<_>>();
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
      &plan_event((20.0, 300, epoch("2026-10-18T17:00:00Z")), (52.0, 10080, epoch("2026-10-25T12:00:00Z"))),
    );
    let provider = CodexAccounts::new(sessions);
    let now = at("2026-10-18T12:00:00Z");
    let payg = option("payg", Some(PoolBilling::Payg));
    assert_eq!(provider.read_usage(&cfg(), &payg, "main", now).unwrap(), None);
    let sub = option("sub", Some(PoolBilling::Subscription));
    assert!(provider.read_usage(&cfg(), &sub, "ext-9", now).is_err());
  }

  #[test]
  fn codex_is_not_hot_relayable_and_takes_no_five_hour_reservation() {
    let provider = CodexAccounts::new(PathBuf::from("/synthetic/sessions"));
    let sub = option("sub", Some(PoolBilling::Subscription));
    assert!(!provider.can_hot_relay(&sub, false));
    assert!(!provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "codex");
  }
}
