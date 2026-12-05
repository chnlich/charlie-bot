//! The OpenCode Go login as an account provider. A subscription `opencode-go/` option runs under one login, `main`, the
//! host's own OpenCode Go login. Those models draw on the Go plan's bucket, which holds the rolling five-hour, weekly and
//! calendar-month windows that the usage response reports.
//!
//! The provider reads the usage response that the usage source already fetched and starts no request of its own.

use std::sync::Arc;

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_registry::backend::Env;
use charliebot_registry::usage::DEFAULT_ACCOUNT_LABEL;

use crate::usage_quota::{OpenCodeQuotaState, draws_on_go_plan, plan_windows};

/// The provider id of the OpenCode Go logins: the `provider` part of their quota bucket keys.
const PROVIDER_ID: &str = "opencode";

/// The scope of the Go plan, which every subscription `opencode-go/` model shares.
const GO_SCOPE: &str = "go";

/// The OpenCode Go login, read from the state the usage source and the member reading share.
pub struct OpenCodeAccounts {
  state: Arc<OpenCodeQuotaState>,
}

impl OpenCodeAccounts {
  pub fn new(state: Arc<OpenCodeQuotaState>) -> Self {
    Self { state }
  }
}

/// Refuse a login label other than the one login an OpenCode Go option has.
fn check_main(label: &str) -> anyhow::Result<()> {
  if label != DEFAULT_ACCOUNT_LABEL {
    anyhow::bail!("opencode has one login, {DEFAULT_ACCOUNT_LABEL:?}; got {label:?}");
  }
  Ok(())
}

impl AccountProvider for OpenCodeAccounts {
  fn provider_id(&self) -> &'static str {
    PROVIDER_ID
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if !draws_on_go_plan(option) {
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
    if !draws_on_go_plan(option) {
      return Ok(option_bucket(option));
    }
    Ok(vec![QuotaBucketKey::Account {
      provider: PROVIDER_ID.to_string(),
      account: label.to_string(),
      scope: GO_SCOPE.to_string(),
    }])
  }

  /// The Go plan's windows from the last successful usage response. `None` for an option off the Go plan and before any
  /// read.
  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    check_main(label)?;
    let Some((windows, sampled_at)) = plan_windows(&self.state, option)? else { return Ok(None) };
    Ok(Some(AccountUsageReading {
      sampled_at: Some(sampled_at),
      windows: quota_windows(&windows, sampled_at, now, |_| GO_SCOPE.to_string())?,
      last_event_at: None,
      // The usage response answered for the login's own access token, so the login was present when it was read.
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
  use charliebot_core::config::PoolBilling;
  use charliebot_core::test_support::synthetic_config;
  use charliebot_registry::usage::{
    PANEL_FETCHED_AT, PANEL_RESETS_AT, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOW_NAME, PANEL_WINDOWS,
  };
  use serde_json::{Map, json};

  use super::*;

  const GO_MODEL: &str = "opencode-go/kimi-k2";

  fn option(id: &str, model: &str, billing: Option<PoolBilling>) -> BackendOption {
    BackendOption {
      id: id.to_string(),
      label: id.to_string(),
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

  /// A provider whose state holds one successful usage response, sampled at 08:00 on 2026-11-07. Its rolling window
  /// resets at 09:00, which passes before the reads below, so that window is dropped.
  fn provider_with_reading() -> OpenCodeAccounts {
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
    OpenCodeAccounts::new(state)
  }

  fn empty_provider() -> OpenCodeAccounts {
    OpenCodeAccounts::new(Arc::new(OpenCodeQuotaState::default()))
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
