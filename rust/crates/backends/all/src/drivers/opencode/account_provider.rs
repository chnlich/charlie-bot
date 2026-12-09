//! The OpenCode Go login as an account provider. A subscription `opencode-go/` option runs under one login, `main`, the
//! host's own OpenCode Go login. Those models draw on the Go plan's bucket, which holds the rolling five-hour, weekly and
//! calendar-month windows that the usage response reports.
//!
//! The provider reads the usage response that the usage source already fetched and starts no request of its own.

use std::sync::Arc;

use charliebot_core::config::BackendOption;
use charliebot_core::utc_datetime::UtcDateTime;

use crate::drivers::opencode::usage_quota::{OpenCodeQuotaState, draws_on_go_plan, plan_windows};
use crate::shared::accounts::{PlanReading, SingleLoginHooks};

/// The scope of the Go plan pool, which every OpenCode Go model shares.
const GO_SCOPE: &str = "go";

/// The OpenCode Go login's hooks, reading the usage state the usage source shares.
pub struct OpenCodeLogin {
  state: Arc<OpenCodeQuotaState>,
}

impl OpenCodeLogin {
  pub fn new(state: Arc<OpenCodeQuotaState>) -> Self {
    Self { state }
  }
}

impl SingleLoginHooks for OpenCodeLogin {
  const PROVIDER_ID: &'static str = "opencode";

  fn draws_on_login(&self, option: &BackendOption, _now: UtcDateTime) -> anyhow::Result<bool> {
    Ok(draws_on_go_plan(option))
  }

  /// A Go model's bucket is the login's Go plan pool. Any other option is held by its own bucket.
  fn bucket_scope(&self, option: &BackendOption, now: UtcDateTime) -> anyhow::Result<Option<String>> {
    if !self.draws_on_login(option, now)? {
      return Ok(None);
    }
    Ok(Some(GO_SCOPE.to_string()))
  }

  /// The Go plan's windows from the last successful usage response. `None` for an option off the Go plan and before any
  /// read.
  fn last_reading(&self, option: &BackendOption, _now: UtcDateTime) -> anyhow::Result<Option<PlanReading>> {
    let Some((windows, sampled)) = plan_windows(&self.state, option)? else { return Ok(None) };
    Ok(Some(PlanReading { windows, sampled, scope: GO_SCOPE.to_string() }))
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::test_support::synthetic_config;
  use charliebot_registry::usage::{
    PANEL_FETCHED_AT, PANEL_RESETS_AT, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOW_NAME, PANEL_WINDOWS,
  };
  use serde_json::{Map, json};

  use super::*;
  use crate::shared::accounts::SingleLoginProvider;
  use charliebot_core::config::{BackendOption, PoolBilling};
  use charliebot_core::slot::QuotaBucketKey;
  use charliebot_core::utc_datetime::UtcDateTime;
  use charliebot_registry::account_usage::{AccountProvider, ProviderAccount};

  const GO_MODEL: &str = "opencode-go/kimi-k2";

  fn option(id: &str, model: &str, billing: Option<PoolBilling>) -> BackendOption {
    BackendOption {
      id: id.to_string(),
      label: id.to_string(),
      model: model.to_string(),
      prompt_overlay: None,
      billing,
      backend_type: OpenCodeLogin::PROVIDER_ID.to_string(),
      type_fields: Default::default(),
      visible: true,
    }
  }

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  /// A provider whose state holds one successful usage response, sampled at 08:00 on 2026-11-07. Its rolling window
  /// resets at 09:00, which passes before the reads below, so that window is dropped.
  fn provider_with_reading() -> SingleLoginProvider<OpenCodeLogin> {
    let state = Arc::new(OpenCodeQuotaState::default());
    let entry = Map::from_iter([
      (PANEL_FETCHED_AT.to_string(), json!("2026-11-07T08:00:00Z")),
      (
        PANEL_WINDOWS.to_string(),
        json!([
          {PANEL_WINDOW_MINUTES: 300, PANEL_UTILIZATION: 90.0, PANEL_RESETS_AT: "2026-11-07T09:00:00Z"},
          {PANEL_WINDOW_MINUTES: 300, PANEL_UTILIZATION: 30.0, PANEL_RESETS_AT: "2026-11-07T12:00:00Z"},
          {PANEL_WINDOW_MINUTES: 10080, PANEL_UTILIZATION: 50.0, PANEL_RESETS_AT: "2026-11-14T00:00:00Z"},
          {PANEL_WINDOW_NAME: "1mo", PANEL_UTILIZATION: 20.0, PANEL_RESETS_AT: "2026-12-01T00:00:00Z"},
        ]),
      ),
    ]);
    state.install_reading(entry);
    SingleLoginProvider::new(OpenCodeLogin::new(state))
  }

  fn empty_provider() -> SingleLoginProvider<OpenCodeLogin> {
    SingleLoginProvider::new(OpenCodeLogin::new(Arc::new(OpenCodeQuotaState::default())))
  }

  #[test]
  fn only_a_go_subscription_option_runs_under_the_main_login() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = empty_provider();
    assert_eq!(
      provider.accounts_for_option(&cfg, &option("go", GO_MODEL, Some(PoolBilling::Subscription))).unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    let other = option("other", "fakeprov/fake-model", Some(PoolBilling::Subscription));
    assert!(provider.accounts_for_option(&cfg, &other).unwrap().is_empty());
    let payg = option("payg", GO_MODEL, Some(PoolBilling::Payg));
    assert!(provider.accounts_for_option(&cfg, &payg).unwrap().is_empty());
  }

  #[test]
  fn the_go_plan_bucket_is_held_by_go_models_and_other_options_by_their_own() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = empty_provider();
    let go = option("go", GO_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(
      provider.quota_buckets(&cfg, &go, Some("main")).unwrap(),
      [QuotaBucketKey::Account { provider: "opencode".into(), account: "main".into(), scope: "go".into() }]
    );
    let other = option("other", "fakeprov/fake-model", Some(PoolBilling::Subscription));
    assert_eq!(
      provider.quota_buckets(&cfg, &other, Some("main")).unwrap(),
      [QuotaBucketKey::Option { option_id: "other".into() }]
    );
    assert_eq!(provider.quota_buckets(&cfg, &go, None).unwrap(), [QuotaBucketKey::Option { option_id: "go".into() }]);
  }

  #[test]
  fn the_reading_keeps_each_go_window_and_the_calendar_month_without_a_length() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = provider_with_reading();
    let go = option("go", GO_MODEL, Some(PoolBilling::Subscription));
    let reading = provider.read_usage(&cfg, &go, "main", at("2026-11-07T10:00:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-11-07T08:00:00Z")));
    let windows =
      reading.windows.iter().map(|window| (window.window_minutes, window.scope.as_str())).collect::<Vec<_>>();
    assert_eq!(windows, [(Some(300), "go"), (Some(10080), "go"), (None, "go")]);
    assert!((reading.windows[0].utilization - 0.30).abs() < 1e-12, "the 09:00 five-hour window is dropped");
    assert!((reading.windows[2].utilization - 0.20).abs() < 1e-12);
    assert!(reading.credentials_present);
    assert_eq!(reading.token_ttl_seconds, None);
  }

  #[test]
  fn a_non_go_option_reads_no_usage_and_an_unknown_login_fails() {
    let cfg = synthetic_config("/synthetic/home");
    let provider = provider_with_reading();
    let now = at("2026-11-07T10:00:00Z");
    let payg = option("payg", GO_MODEL, Some(PoolBilling::Payg));
    assert_eq!(provider.read_usage(&cfg, &payg, "main", now).unwrap(), None);
    let other = option("other", "fakeprov/fake-model", Some(PoolBilling::Subscription));
    assert_eq!(provider.read_usage(&cfg, &other, "main", now).unwrap(), None);
    let go = option("go", GO_MODEL, Some(PoolBilling::Subscription));
    assert!(provider.read_usage(&cfg, &go, "ext-1", now).is_err());
  }

  #[test]
  fn a_provider_with_no_usage_response_has_no_usage_reading() {
    let cfg = synthetic_config("/synthetic/home");
    let go = option("go", GO_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(empty_provider().read_usage(&cfg, &go, "main", at("2026-11-07T10:00:00Z")).unwrap(), None);
  }

  #[test]
  fn opencode_is_not_hot_relayable_and_takes_no_five_hour_reservation() {
    let provider = empty_provider();
    let go = option("go", GO_MODEL, Some(PoolBilling::Subscription));
    assert!(!provider.can_hot_relay(&go, false));
    assert!(!provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "opencode");
  }
}
