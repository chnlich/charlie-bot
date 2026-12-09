//! The Antigravity login as an account provider. A `billing: subscription` option runs under one login, `main`, the
//! host's own Antigravity login. Each model's quota is the quota of its group in the last successful `agy /usage`
//! response.
//!
//! The provider reads that response's stored state and starts no `agy` process of its own.

use std::sync::Arc;

use charliebot_core::config::{BackendOption, PoolBilling};
use charliebot_core::utc_datetime::UtcDateTime;

use crate::drivers::antigravity::usage_quota::{AntigravityQuotaState, model_reading};
use crate::shared::accounts::{PlanReading, SingleLoginHooks};

/// The Antigravity login's hooks, reading the usage state the usage source and the CLI reading share.
pub struct AntigravityLogin {
  state: Arc<AntigravityQuotaState>,
}

impl AntigravityLogin {
  pub fn new(state: Arc<AntigravityQuotaState>) -> Self {
    Self { state }
  }
}

impl SingleLoginHooks for AntigravityLogin {
  const PROVIDER_ID: &'static str = "antigravity";

  fn draws_on_login(&self, option: &BackendOption, _now: UtcDateTime) -> anyhow::Result<bool> {
    Ok(option.billing == Some(PoolBilling::Subscription))
  }

  /// The bucket of the model's quota group. A model whose group no successful response has named yet is held by its
  /// own bucket until one does.
  fn bucket_scope(&self, option: &BackendOption, _now: UtcDateTime) -> anyhow::Result<Option<String>> {
    Ok(model_reading(&self.state, option).map(|reading| reading.group))
  }

  fn last_reading(&self, option: &BackendOption, _now: UtcDateTime) -> anyhow::Result<Option<PlanReading>> {
    Ok(model_reading(&self.state, option).map(|reading| PlanReading {
      windows: reading.windows,
      sampled: reading.sampled,
      scope: reading.group,
    }))
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use charliebot_core::test_support::synthetic_config;
  use serde_json::{Map, json};

  use super::*;
  use crate::drivers::antigravity::usage_quota::ModelReading;
  use crate::shared::accounts::SingleLoginProvider;
  use charliebot_core::config::{BackendOption, PoolBilling};
  use charliebot_core::slot::QuotaBucketKey;
  use charliebot_core::utc_datetime::UtcDateTime;
  use charliebot_registry::account_usage::{AccountProvider, ProviderAccount};

  fn option(model: &str, billing: Option<PoolBilling>) -> BackendOption {
    BackendOption {
      id: model.to_string(),
      label: model.to_string(),
      model: model.to_string(),
      prompt_overlay: None,
      billing,
      backend_type: AntigravityLogin::PROVIDER_ID.to_string(),
      type_fields: Default::default(),
      visible: true,
    }
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  /// A provider whose state holds one successful response: `model` belongs to the group `group`, whose five-hour
  /// window reset before the read and whose weekly window reset after it.
  fn provider_with_reading(model: &str, group: &str) -> SingleLoginProvider<AntigravityLogin> {
    let state = Arc::new(AntigravityQuotaState::default());
    let sampled = at("2026-12-04T09:00:00Z");
    let windows = vec![
      json!({"utilization": 40.0, "window_minutes": 300, "resets_at": "2026-12-04T09:30:00Z"}),
      json!({"utilization": 25.0, "window_minutes": 10080, "resets_at": "2026-12-10T00:00:00Z"}),
    ];
    let readings = HashMap::from([(model.to_string(), ModelReading { group: group.to_string(), windows, sampled })]);
    state.install_reading(Map::new(), readings);
    SingleLoginProvider::new(AntigravityLogin::new(state))
  }

  fn empty_provider() -> SingleLoginProvider<AntigravityLogin> {
    SingleLoginProvider::new(AntigravityLogin::new(Arc::new(AntigravityQuotaState::default())))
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
