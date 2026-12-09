//! The Devin login as an account provider. A `billing: subscription` option runs under one login, `main`, the host's own
//! Devin login. A paid model draws on the login's plan pool, whose daily and weekly windows the status endpoint reports.
//! A free model has no plan window, so it is held by its own option bucket.
//!
//! The provider reads the status that the usage source already fetched and starts no request of its own.

use std::sync::Arc;

use charliebot_core::config::{BackendOption, PoolBilling};
use charliebot_core::utc_datetime::UtcDateTime;

use crate::drivers::devin::usage_quota::{DevinQuotaState, model_windows};
use crate::shared::accounts::{PlanReading, SingleLoginHooks};

/// The scope of the plan pool, which every paid subscription Devin model shares.
const PLAN_SCOPE: &str = "*";

/// The Devin login's hooks, reading the state the usage source and the member reading share.
pub struct DevinLogin {
  state: Arc<DevinQuotaState>,
}

impl DevinLogin {
  pub fn new(state: Arc<DevinQuotaState>) -> Self {
    Self { state }
  }
}

impl SingleLoginHooks for DevinLogin {
  const PROVIDER_ID: &'static str = "devin";

  fn draws_on_login(&self, option: &BackendOption, _now: UtcDateTime) -> anyhow::Result<bool> {
    Ok(option.billing == Some(PoolBilling::Subscription))
  }

  /// A paid model's bucket is the login's plan pool. A free model, which the catalog names, is held by its own bucket.
  fn bucket_scope(&self, option: &BackendOption, now: UtcDateTime) -> anyhow::Result<Option<String>> {
    if !self.draws_on_login(option, now)? || self.state.is_free_model(&option.model) {
      return Ok(None);
    }
    Ok(Some(PLAN_SCOPE.to_string()))
  }

  /// The plan windows of the last successful status read. `None` for a free or pay-as-you-go option and before any read.
  fn last_reading(&self, option: &BackendOption, _now: UtcDateTime) -> anyhow::Result<Option<PlanReading>> {
    let Some((windows, sampled)) = model_windows(&self.state, option)? else { return Ok(None) };
    Ok(Some(PlanReading { windows, sampled, scope: PLAN_SCOPE.to_string() }))
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;

  use charliebot_core::test_support::synthetic_config;
  use charliebot_registry::usage::{
    PANEL_FETCHED_AT, PANEL_RESETS_AT, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOWS,
  };
  use serde_json::{Map, json};

  use super::*;
  use crate::shared::accounts::SingleLoginProvider;
  use charliebot_core::config::{BackendOption, PoolBilling};
  use charliebot_core::slot::QuotaBucketKey;
  use charliebot_core::utc_datetime::UtcDateTime;
  use charliebot_registry::account_usage::{AccountProvider, ProviderAccount};

  const FREE_MODEL: &str = "free-model";
  const PAID_MODEL: &str = "paid-model";

  fn option(id: &str, model: &str, billing: Option<PoolBilling>) -> BackendOption {
    BackendOption {
      id: id.to_string(),
      label: id.to_string(),
      model: model.to_string(),
      prompt_overlay: None,
      billing,
      backend_type: DevinLogin::PROVIDER_ID.to_string(),
      type_fields: Default::default(),
      visible: true,
    }
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  /// A provider whose state holds one successful status read, sampled at 08:19 on 2026-11-07. The daily window resets
  /// at 2026-11-08 and the weekly window reset at 09:00 on 2026-11-07, which passes before the reads below.
  fn provider_with_reading() -> SingleLoginProvider<DevinLogin> {
    let state = Arc::new(DevinQuotaState::default());
    let entry = Map::from_iter([
      (PANEL_FETCHED_AT.to_string(), json!("2026-11-07T08:19:00Z")),
      (
        PANEL_WINDOWS.to_string(),
        json!([
          {PANEL_WINDOW_MINUTES: 1440, PANEL_UTILIZATION: 18.0, PANEL_RESETS_AT: "2026-11-08T00:01:00Z"},
          {PANEL_WINDOW_MINUTES: 10080, PANEL_UTILIZATION: 40.0, PANEL_RESETS_AT: "2026-11-07T09:00:00Z"},
        ]),
      ),
    ]);
    state.install_reading(entry, HashSet::from([FREE_MODEL.to_string()]));
    SingleLoginProvider::new(DevinLogin::new(state))
  }

  fn empty_provider() -> SingleLoginProvider<DevinLogin> {
    SingleLoginProvider::new(DevinLogin::new(Arc::new(DevinQuotaState::default())))
  }

  #[test]
  fn only_a_subscription_option_runs_under_the_main_login() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = empty_provider();
    assert_eq!(
      provider.accounts_for_option(&cfg, &option("sub", PAID_MODEL, Some(PoolBilling::Subscription))).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert!(
      provider.accounts_for_option(&cfg, &option("payg", PAID_MODEL, Some(PoolBilling::Payg))).unwrap().is_empty()
    );
  }

  #[test]
  fn a_paid_model_draws_on_the_plan_pool_and_a_free_model_on_its_own_bucket() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = provider_with_reading();
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(
      provider.quota_buckets(&cfg, &paid, Some("main")).unwrap(),
      [QuotaBucketKey::Account { provider: "devin".into(), account: "main".into(), scope: "*".into() }]
    );
    let free = option("free", FREE_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(
      provider.quota_buckets(&cfg, &free, Some("main")).unwrap(),
      [QuotaBucketKey::Option { option_id: "free".into() }]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, &paid, None).unwrap(),
      [QuotaBucketKey::Option { option_id: "paid".into() }]
    );
  }

  #[test]
  fn the_reading_keeps_the_unexpired_plan_window_and_drops_the_one_that_reset() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = provider_with_reading();
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    let reading = provider.read_usage(&cfg, &paid, "main", at("2026-11-07T10:00:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-11-07T08:19:00Z")));
    let windows =
      reading.windows.iter().map(|window| (window.window_minutes, window.scope.as_str())).collect::<Vec<_>>();
    assert_eq!(windows, [(Some(1440), "*")]);
    assert!((reading.windows[0].utilization - 0.18).abs() < 1e-12);
    assert!(reading.credentials_present);
    assert_eq!(reading.token_ttl_seconds, None);
  }

  #[test]
  fn a_free_or_pay_as_you_go_option_reads_no_usage_and_an_unknown_login_fails() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = provider_with_reading();
    let now = at("2026-11-07T10:00:00Z");
    let free = option("free", FREE_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(provider.read_usage(&cfg, &free, "main", now).unwrap(), None);
    let payg = option("payg", PAID_MODEL, Some(PoolBilling::Payg));
    assert_eq!(provider.read_usage(&cfg, &payg, "main", now).unwrap(), None);
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    assert!(provider.read_usage(&cfg, &paid, "ext-1", now).is_err());
  }

  #[test]
  fn a_provider_with_no_status_read_has_no_usage_reading() {
    let cfg = synthetic_config("/synthetic/home");
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(empty_provider().read_usage(&cfg, &paid, "main", at("2026-11-07T10:00:00Z")).unwrap(), None);
  }

  #[test]
  fn devin_is_not_hot_relayable_and_takes_no_five_hour_reservation() {
    let provider = empty_provider();
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    assert!(!provider.can_hot_relay(&paid, false));
    assert!(!provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "devin");
  }
}
