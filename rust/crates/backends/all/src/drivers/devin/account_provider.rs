//! The Devin logins as an account provider. A `billing: subscription` option runs under the login of its `data_home`, or
//! under the host's own login (`main`) when it names none. A paid model draws on that login's plan pool, whose daily and
//! weekly windows the status endpoint reports. A free model has no plan window, so it is held by its own option bucket.
//! Before the first status read after a start, no model is known to be free, so every subscription option also checks its
//! own bucket, which a refusal recorded in that window holds beside the plan pool: the hold stays in force when the read
//! names the model free.
//!
//! The provider reads the status that the usage source already fetched and starts no request of its own.

use std::sync::Arc;

use anyhow::bail;
use charliebot_core::config::{BackendOption, CharlieBotConfig, PoolBilling};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{
  ALL_MODELS, AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_services::backend::Env;

use crate::drivers::devin::logins::{DevinLogin, DevinLogins};
use crate::drivers::devin::usage_quota::model_windows;

const PROVIDER_ID: &str = "devin";

/// The account provider of the `devin` type, over the logins that its options run under.
pub struct DevinAccountProvider {
  logins: Arc<DevinLogins>,
}

impl DevinAccountProvider {
  pub fn new(logins: Arc<DevinLogins>) -> Self {
    Self { logins }
  }

  /// The login that `option` runs under, which must be the login that `label` names.
  fn login_named(&self, option: &BackendOption, label: &str) -> anyhow::Result<Arc<DevinLogin>> {
    let login = self.logins.login_of(option)?;
    if login.label() != label {
      bail!("devin option {} runs under login {:?}; got {label:?}", option.id, login.label());
    }
    Ok(login)
  }
}

impl AccountProvider for DevinAccountProvider {
  fn provider_id(&self) -> &'static str {
    PROVIDER_ID
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if option.billing != Some(PoolBilling::Subscription) {
      return Ok(Vec::new());
    }
    let login = self.logins.login_of(option)?;
    Ok(vec![ProviderAccount { label: login.label().to_string(), config_dir: None }])
  }

  /// A paid model's bucket is its login's plan pool, then its own bucket: a refusal recorded before the first status
  /// read holds it too, so the hold stays in force when the read names the model free. A free model, which the catalog
  /// names, and a pay-as-you-go option are held by their own bucket alone.
  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let Some(label) = label else { return Ok(option_bucket(option)) };
    let login = self.login_named(option, label)?;
    if option.billing != Some(PoolBilling::Subscription)
      || login.state().is_free_model(&option.model)
    {
      return Ok(option_bucket(option));
    }
    let mut buckets = vec![QuotaBucketKey::Account {
      provider: PROVIDER_ID.to_string(),
      account: label.to_string(),
      scope: ALL_MODELS.to_string(),
    }];
    buckets.extend(option_bucket(option));
    Ok(buckets)
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let login = self.login_named(option, label)?;
    let Some((windows, sampled)) = model_windows(login.state(), option)? else { return Ok(None) };
    Ok(Some(AccountUsageReading {
      sampled_at: Some(sampled),
      windows: quota_windows(&windows, sampled, now, |_| ALL_MODELS.to_string())?,
      last_event_at: None,
      // The reading came from the login itself, so the login was present when it was read.
      credentials_present: true,
      token_ttl_seconds: None,
    }))
  }

  /// A Devin run's `XDG_DATA_HOME` comes from its option's `data_home` in the driver's environment, so a login adds no
  /// variable here.
  fn account_env(&self, cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    if !self.logins.logins_of(cfg)?.iter().any(|login| login.label() == label) {
      bail!("no devin option of the config runs under login {label:?}");
    }
    Ok(Env::new())
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;
  use std::path::{Path, PathBuf};

  use charliebot_agents::cli_base::CliHost;
  use charliebot_agents::quota_ledger::{CooldownReason, QuotaLedger};
  use charliebot_agents::slot_reservation::ReservationTable;
  use charliebot_agents::slot_selector::{RotationPositions, SelectionContext, SlotSelector};
  use charliebot_core::slot::Slot;
  use charliebot_core::test_support::synthetic_config;
  use charliebot_services::RuntimeHooks;
  use charliebot_services::usage::{
    PANEL_FETCHED_AT, PANEL_RESETS_AT, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOWS,
  };
  use serde_json::{Map, Value, json};

  use super::*;
  use crate::shared::test_support::{at, backend_option};

  const FREE_MODEL: &str = "free-model";
  const PAID_MODEL: &str = "paid-model";
  const SYNTHETIC_HOME: &str = "/synthetic/home";

  fn logins() -> Arc<DevinLogins> {
    Arc::new(DevinLogins::new(CliHost { path: String::new(), home: PathBuf::from(SYNTHETIC_HOME) }))
  }

  fn option(id: &str, model: &str, billing: Option<PoolBilling>) -> BackendOption {
    backend_option(id, PROVIDER_ID, model, billing)
  }

  /// A config whose backend options are `options`.
  fn config_with(options: Vec<BackendOption>) -> CharlieBotConfig {
    let mut cfg = synthetic_config(SYNTHETIC_HOME);
    cfg.backends.options = options;
    cfg
  }

  /// A successful status reading sampled at 08:19 on 2026-11-07. The daily window (18% used)
  /// resets at 2026-11-08 and the weekly window (40% used) at 09:00 on 2026-11-07, which passes
  /// before the reads below.
  fn plan_reading() -> Map<String, Value> {
    Map::from_iter([
      (PANEL_FETCHED_AT.to_string(), json!("2026-11-07T08:19:00Z")),
      (
        PANEL_WINDOWS.to_string(),
        json!([
          {PANEL_WINDOW_MINUTES: 1440, PANEL_UTILIZATION: 18.0, PANEL_RESETS_AT: "2026-11-08T00:01:00Z"},
          {PANEL_WINDOW_MINUTES: 10080, PANEL_UTILIZATION: 40.0, PANEL_RESETS_AT: "2026-11-07T09:00:00Z"},
        ]),
      ),
    ])
  }

  /// A provider whose host login holds the [`plan_reading`].
  fn provider_with_reading() -> DevinAccountProvider {
    let logins = logins();
    logins
      .login(None)
      .unwrap()
      .state()
      .install_reading(plan_reading(), HashSet::from([FREE_MODEL.to_string()]));
    DevinAccountProvider::new(logins)
  }

  /// A subscription option that runs under the login at `data_home`.
  fn option_under(id: &str, data_home: &str) -> BackendOption {
    let mut option = option(id, PAID_MODEL, Some(PoolBilling::Subscription));
    option.type_fields = serde_yaml::from_str(&format!("data_home: {data_home}\n")).unwrap();
    option
  }

  /// The plan pool bucket of the login labelled `label`.
  fn account_bucket(label: &str) -> QuotaBucketKey {
    QuotaBucketKey::Account {
      provider: PROVIDER_ID.into(),
      account: label.into(),
      scope: ALL_MODELS.into(),
    }
  }

  fn own_bucket(option_id: &str) -> QuotaBucketKey {
    QuotaBucketKey::Option { option_id: option_id.into() }
  }

  /// A selector over a registry whose only account provider is `provider`, a ledger in `home`, and `cfg`.
  fn selector_with<'a>(
    cfg: &'a CharlieBotConfig,
    provider: DevinAccountProvider,
    home: &Path,
  ) -> SlotSelector<'a> {
    let mut registry = RuntimeHooks::new();
    registry.account_provider(PROVIDER_ID, Arc::new(provider)).unwrap();
    SlotSelector::new(
      cfg,
      Arc::new(registry),
      Arc::new(QuotaLedger::open(home)),
      Arc::new(ReservationTable::new(true)),
      Arc::new(RotationPositions::default()),
    )
  }

  /// The slot a subscription option's only login gives a run that names none.
  fn login_slot(option_id: &str) -> Slot {
    Slot { option_id: option_id.into(), account_label: Some("main".into()) }
  }

  #[test]
  fn before_a_status_read_a_free_model_still_checks_the_bucket_that_holds_it() {
    let cfg = synthetic_config(SYNTHETIC_HOME);
    let free = option("free", FREE_MODEL, Some(PoolBilling::Subscription));
    let held = provider_with_reading().quota_buckets(&cfg, &free, Some("main")).unwrap();
    let unread =
      DevinAccountProvider::new(logins()).quota_buckets(&cfg, &free, Some("main")).unwrap();
    assert!(held.iter().all(|bucket| unread.contains(bucket)), "{unread:?}");
  }

  #[test]
  fn a_rate_limit_before_the_first_status_read_keeps_a_free_model_out_until_the_reset() {
    let logins = logins();
    let cfg = config_with(vec![option("free", FREE_MODEL, Some(PoolBilling::Subscription))]);
    let home = tempfile::tempdir().unwrap();
    let selector = selector_with(&cfg, DevinAccountProvider::new(Arc::clone(&logins)), home.path());
    let now = at("2026-11-07T05:29:00Z");
    let reset = at("2026-11-07T15:01:00Z");

    selector
      .record_failure(
        &login_slot("free"),
        None,
        CooldownReason::QuotaError,
        "Reached free model rate limit",
        Some(reset),
        now,
      )
      .unwrap()
      .expect("the refusal records a hold");

    // The first status read names the model free, which narrows the buckets it checks to its own.
    logins
      .login(None)
      .unwrap()
      .state()
      .install_reading(plan_reading(), HashSet::from([FREE_MODEL.to_string()]));

    let held = SelectionContext::new(at("2026-11-07T06:00:00Z"));
    let selection = selector.peek("free", &held).unwrap();
    assert!(selection.choice.is_none(), "{selection:?}");
    assert_eq!(selection.skipped[0].recovers_at, Some(reset));
    assert_eq!(selector.cooling_until("free", &held).unwrap(), Some(reset));
    let after = SelectionContext::new(at("2026-11-07T15:02:00Z"));
    assert!(
      selector.peek("free", &after).unwrap().choice.is_some(),
      "the hold ends at the stated reset"
    );
  }

  #[test]
  fn a_rate_limit_holds_a_paid_model_until_a_status_read_shows_use_left_in_the_plan_pool() {
    let logins = logins();
    let cfg = config_with(vec![option("paid", PAID_MODEL, Some(PoolBilling::Subscription))]);
    let home = tempfile::tempdir().unwrap();
    let selector = selector_with(&cfg, DevinAccountProvider::new(Arc::clone(&logins)), home.path());
    let now = at("2026-11-07T05:29:00Z");
    let reset = at("2026-11-07T15:01:00Z");

    selector
      .record_failure(
        &login_slot("paid"),
        None,
        CooldownReason::QuotaError,
        "rate limit rejected",
        Some(reset),
        now,
      )
      .unwrap()
      .expect("the refusal records a hold");

    let held = SelectionContext::new(at("2026-11-07T06:00:00Z"));
    assert!(selector.peek("paid", &held).unwrap().choice.is_none());

    // The first status read names no model free and shows use left in the plan pool, so it lifts the hold.
    logins.login(None).unwrap().state().install_reading(plan_reading(), HashSet::new());
    assert!(selector.peek("paid", &held).unwrap().choice.is_some());
    for bucket in [account_bucket("main"), own_bucket("paid")] {
      assert!(
        selector.ledger().active(&bucket, at("2026-11-07T06:00:00Z")).unwrap().is_some(),
        "{bucket:?} holds the refusal"
      );
    }
  }

  #[test]
  fn only_a_subscription_option_runs_under_the_host_login() {
    let cfg = synthetic_config(SYNTHETIC_HOME);
    let provider = DevinAccountProvider::new(logins());
    assert_eq!(
      provider
        .accounts_for_option(&cfg, &option("sub", PAID_MODEL, Some(PoolBilling::Subscription)))
        .unwrap(),
      [ProviderAccount { label: "main".into(), config_dir: None }]
    );
    assert!(
      provider
        .accounts_for_option(&cfg, &option("payg", PAID_MODEL, Some(PoolBilling::Payg)))
        .unwrap()
        .is_empty()
    );
  }

  #[test]
  fn a_data_home_option_runs_under_a_login_labelled_by_its_directory() {
    let cfg = synthetic_config(SYNTHETIC_HOME);
    let provider = DevinAccountProvider::new(logins());
    let mut company = option("company", PAID_MODEL, Some(PoolBilling::Subscription));
    company.type_fields = serde_yaml::from_str("data_home: /synthetic/team-login\n").unwrap();
    assert_eq!(
      provider.accounts_for_option(&cfg, &company).unwrap(),
      [ProviderAccount { label: "team-login".into(), config_dir: None }]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, &company, Some("team-login")).unwrap(),
      [account_bucket("team-login"), own_bucket("company")]
    );
    let now = at("2026-11-07T10:00:00Z");
    assert!(provider.read_usage(&cfg, &company, "main", now).is_err());
  }

  #[test]
  fn two_logins_keep_their_own_accounts_buckets_and_readings() {
    let cfg = synthetic_config(SYNTHETIC_HOME);
    let logins = logins();
    logins
      .login(Some(PathBuf::from("/synthetic/login-a")))
      .unwrap()
      .state()
      .install_reading(plan_reading(), HashSet::new());
    let provider = DevinAccountProvider::new(logins);
    let pro = option_under("swe-pro", "/synthetic/login-a");
    let flash = option_under("swe-flash", "/synthetic/login-b");
    let now = at("2026-11-07T10:00:00Z");

    assert_eq!(
      provider.accounts_for_option(&cfg, &pro).unwrap(),
      [ProviderAccount { label: "login-a".into(), config_dir: None }]
    );
    assert_eq!(
      provider.accounts_for_option(&cfg, &flash).unwrap(),
      [ProviderAccount { label: "login-b".into(), config_dir: None }]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, &pro, Some("login-a")).unwrap(),
      [account_bucket("login-a"), own_bucket("swe-pro")]
    );
    assert_eq!(
      provider.quota_buckets(&cfg, &flash, Some("login-b")).unwrap(),
      [account_bucket("login-b"), own_bucket("swe-flash")]
    );
    // Login-a's reading belongs to login-a alone: login-b has none, and neither option reads
    // the other's login.
    let reading = provider.read_usage(&cfg, &pro, "login-a", now).unwrap().unwrap();
    assert!((reading.windows[0].utilization - 0.18).abs() < 1e-12);
    assert_eq!(provider.read_usage(&cfg, &flash, "login-b", now).unwrap(), None);
    assert!(provider.read_usage(&cfg, &flash, "login-a", now).is_err());
    assert!(provider.read_usage(&cfg, &pro, "login-b", now).is_err());
  }

  #[test]
  fn a_paid_model_draws_on_the_plan_pool_and_a_free_model_on_its_own_bucket() {
    let cfg = synthetic_config(SYNTHETIC_HOME);
    let provider = provider_with_reading();
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(
      provider.quota_buckets(&cfg, &paid, Some("main")).unwrap(),
      [account_bucket("main"), own_bucket("paid")]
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
    let cfg = synthetic_config(SYNTHETIC_HOME);
    let provider = provider_with_reading();
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    let reading =
      provider.read_usage(&cfg, &paid, "main", at("2026-11-07T10:00:00Z")).unwrap().unwrap();
    assert_eq!(reading.sampled_at, Some(at("2026-11-07T08:19:00Z")));
    let windows = reading
      .windows
      .iter()
      .map(|window| (window.window_minutes, window.scope.as_str()))
      .collect::<Vec<_>>();
    assert_eq!(windows, [(Some(1440), "*")]);
    assert!((reading.windows[0].utilization - 0.18).abs() < 1e-12);
    assert!(reading.credentials_present);
    assert_eq!(reading.token_ttl_seconds, None);
  }

  #[test]
  fn a_free_or_pay_as_you_go_option_reads_no_usage_and_an_unknown_login_fails() {
    let cfg = synthetic_config(SYNTHETIC_HOME);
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
    let cfg = synthetic_config(SYNTHETIC_HOME);
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    assert_eq!(
      DevinAccountProvider::new(logins())
        .read_usage(&cfg, &paid, "main", at("2026-11-07T10:00:00Z"))
        .unwrap(),
      None
    );
  }

  #[test]
  fn an_account_env_names_only_a_configured_login() {
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    let cfg = config_with(vec![paid]);
    let provider = DevinAccountProvider::new(logins());
    assert!(provider.account_env(&cfg, "main").unwrap().is_empty());
    assert!(provider.account_env(&cfg, "ext-1").is_err());
  }

  #[test]
  fn devin_is_not_hot_relayable_and_takes_no_five_hour_reservation() {
    let provider = DevinAccountProvider::new(logins());
    let paid = option("paid", PAID_MODEL, Some(PoolBilling::Subscription));
    assert!(!provider.can_hot_relay(&paid, false));
    assert!(!provider.reserves_five_hour_headroom());
    assert_eq!(provider.provider_id(), "devin");
  }
}
