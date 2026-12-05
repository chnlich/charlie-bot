//! The Antigravity login as an account provider. A `billing: subscription` option runs under one login, `main`, the
//! host's own Antigravity login. Each model's quota is the quota of its group in the last successful `agy /usage`
//! response.
//!
//! The provider reads that response's stored state and starts no `agy` process of its own.

use std::sync::Arc;

use anyhow::bail;
use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_registry::backend::Env;
use charliebot_registry::usage::DEFAULT_ACCOUNT_LABEL;

use crate::usage_quota::{AntigravityQuotaState, model_reading};

/// The provider id of the Antigravity logins: the `provider` part of their quota bucket keys.
const PROVIDER_ID: &str = "antigravity";

/// The Antigravity login, read from the state the usage source and the Auto reading share.
pub struct AntigravityAccounts {
  state: Arc<AntigravityQuotaState>,
}

impl AntigravityAccounts {
  pub fn new(state: Arc<AntigravityQuotaState>) -> Self {
    Self { state }
  }
}

/// Whether the option draws on the subscription login.
fn is_subscription(option: &BackendOption) -> bool {
  option.billing == Some(PoolBilling::Subscription)
}

/// Refuse a login label other than the one login an Antigravity option has.
fn check_main(label: &str) -> anyhow::Result<()> {
  if label != DEFAULT_ACCOUNT_LABEL {
    bail!("antigravity has one login, {DEFAULT_ACCOUNT_LABEL:?}; got {label:?}");
  }
  Ok(())
}

impl AccountProvider for AntigravityAccounts {
  fn provider_id(&self) -> &'static str {
    PROVIDER_ID
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if !is_subscription(option) {
      return Ok(Vec::new());
    }
    Ok(vec![ProviderAccount { label: DEFAULT_ACCOUNT_LABEL.to_string(), config_dir: None }])
  }

  /// The bucket of the model's quota group. A model whose group no successful response has named yet is held by its
  /// own bucket until one does.
  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let Some(label) = label else { return Ok(option_bucket(option)) };
    check_main(label)?;
    let Some(reading) = model_reading(&self.state, option) else { return Ok(option_bucket(option)) };
    Ok(vec![QuotaBucketKey::Account {
      provider: PROVIDER_ID.to_string(),
      account: label.to_string(),
      scope: reading.group,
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
    let Some(reading) = model_reading(&self.state, option) else { return Ok(None) };
    let group = reading.group.clone();
    Ok(Some(AccountUsageReading {
      sampled_at: Some(reading.sampled),
      windows: quota_windows(&reading.windows, reading.sampled, now, |_| group.clone())?,
      last_event_at: None,
      // The CLI answered `/usage`, which it does only with its own login, so the login was present when it was read.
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
  use std::collections::HashMap;

  use charliebot_core::test_support::synthetic_config;
  use serde_json::{Map, json};

  use super::*;
  use crate::usage_quota::ModelReading;

  fn option(model: &str, billing: Option<PoolBilling>) -> BackendOption {
    BackendOption {
      id: model.to_string(),
      label: model.to_string(),
      model: model.to_string(),
      prompt_overlay: None,
      billing,
      backend_type: PROVIDER_ID.to_string(),
      type_fields: Default::default(),
      visible: true,
    }
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  /// A provider whose state holds one successful response: `model` belongs to the group `group`, whose five-hour
  /// window reset before the read and whose weekly window reset after it.
  fn provider_with_reading(model: &str, group: &str) -> AntigravityAccounts {
    let state = Arc::new(AntigravityQuotaState::default());
    let sampled = at("2026-12-04T09:00:00Z");
    let windows = vec![
      json!({"utilization": 40.0, "window_minutes": 300, "resets_at": "2026-12-04T09:30:00Z"}),
      json!({"utilization": 25.0, "window_minutes": 10080, "resets_at": "2026-12-10T00:00:00Z"}),
    ];
    let readings = HashMap::from([(model.to_string(), ModelReading { group: group.to_string(), windows, sampled })]);
    state.install_reading(Map::new(), readings);
    AntigravityAccounts::new(state)
  }

  fn empty_provider() -> AntigravityAccounts {
    AntigravityAccounts::new(Arc::new(AntigravityQuotaState::default()))
  }

  #[test]
  fn only_a_subscription_option_runs_under_the_main_login() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = empty_provider();
    assert_eq!(
      provider.accounts_for_option(&cfg, &option("gemini-pro", Some(PoolBilling::Subscription))).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert!(provider.accounts_for_option(&cfg, &option("gemini-pro", Some(PoolBilling::Payg))).unwrap().is_empty());
  }

  #[test]
  fn the_login_draws_on_its_model_group_and_an_unmeasured_model_on_its_own_bucket() {
    let cfg = synthetic_config("/synthetic/home");
    let measured = provider_with_reading("gemini-pro", "Gemini Pro");
    let sub = option("gemini-pro", Some(PoolBilling::Subscription));
    assert_eq!(
      measured.quota_buckets(&cfg, &sub, Some("main")).unwrap(),
      [QuotaBucketKey::Account { provider: "antigravity".into(), account: "main".into(), scope: "Gemini Pro".into() }]
    );
    let unmeasured = empty_provider();
    assert_eq!(
      unmeasured.quota_buckets(&cfg, &sub, Some("main")).unwrap(),
      [QuotaBucketKey::Option { option_id: "gemini-pro".into() }]
    );
  }

  #[test]
  fn the_reading_keeps_each_group_window_under_the_group_and_drops_the_reset_one() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = provider_with_reading("gemini-pro", "Gemini Pro");
    let sub = option("gemini-pro", Some(PoolBilling::Subscription));
    let reading = provider.read_usage(&cfg, &sub, "main", at("2026-12-04T10:00:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-12-04T09:00:00Z")));
    let windows =
      reading.windows.iter().map(|window| (window.window_minutes, window.scope.as_str())).collect::<Vec<_>>();
    assert_eq!(windows, [(Some(10080), "Gemini Pro")], "the five-hour window reset after its sample and is dropped");
    assert!(reading.credentials_present);
  }

  #[test]
  fn a_non_subscription_option_reads_no_usage_and_an_unknown_login_fails() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = provider_with_reading("gemini-pro", "Gemini Pro");
    let payg = option("gemini-pro", Some(PoolBilling::Payg));
    assert_eq!(provider.read_usage(&cfg, &payg, "main", at("2026-12-04T10:00:00Z")).unwrap(), None);
    let sub = option("gemini-pro", Some(PoolBilling::Subscription));
    assert!(provider.read_usage(&cfg, &sub, "ext-1", at("2026-12-04T10:00:00Z")).is_err());
  }

  #[test]
  fn antigravity_is_not_hot_relayable_and_takes_no_five_hour_reservation() {
    let provider = empty_provider();
    let sub = option("gemini-pro", Some(PoolBilling::Subscription));
    assert!(!provider.can_hot_relay(&sub, false));
    assert!(!provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "antigravity");
  }
}
