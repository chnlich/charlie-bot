//! The account provider of a backend whose type has one login, `main`: the host's own login for that backend.
//!
//! A provider names its login's quota bucket and reads the login's usage windows. Those two parts differ per backend,
//! so a backend supplies them as `SingleLoginHooks`; the account provider around them is the same for all four.

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket, quota_windows,
};
use charliebot_services::backend::Env;
use charliebot_services::usage::DEFAULT_ACCOUNT_LABEL;
use serde_json::Value;

/// The windows of a backend's last successful read of one option, with the time it was sampled and the scope that
/// names their bucket.
pub struct PlanReading {
  pub windows: Vec<Value>,
  pub sampled: UtcDateTime,
  pub scope: String,
}

/// What a single-login backend tells its account provider.
pub trait SingleLoginHooks: Send + Sync {
  /// The provider id: the `provider` part of the quota bucket keys the login draws on, and the backend's type name.
  const PROVIDER_ID: &'static str;

  /// Whether `option` runs under the login at `now`. An option that does not draws on no login.
  fn draws_on_login(&self, option: &BackendOption, now: UtcDateTime) -> anyhow::Result<bool>;

  /// The scope of the login's bucket that `option` draws on at `now`, or None when the option is held by its own
  /// bucket.
  fn bucket_scope(
    &self,
    option: &BackendOption,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<String>>;

  /// The last successful reading of `option`, or None before any reading and for an option the backend does not
  /// read.
  fn last_reading(
    &self,
    option: &BackendOption,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<PlanReading>>;
}

/// The account provider of one single-login backend, over the hooks that backend supplies.
pub struct SingleLoginProvider<H> {
  hooks: H,
}

impl<H: SingleLoginHooks> SingleLoginProvider<H> {
  pub fn new(hooks: H) -> Self {
    Self { hooks }
  }

  /// Refuse a login label other than the one login the backend has.
  fn check_main(label: &str) -> anyhow::Result<()> {
    if label != DEFAULT_ACCOUNT_LABEL {
      anyhow::bail!("{} has one login, {DEFAULT_ACCOUNT_LABEL:?}; got {label:?}", H::PROVIDER_ID);
    }
    Ok(())
  }
}

impl<H: SingleLoginHooks> AccountProvider for SingleLoginProvider<H> {
  fn provider_id(&self) -> &'static str {
    H::PROVIDER_ID
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if !self.hooks.draws_on_login(option, UtcDateTime::now())? {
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
    Self::check_main(label)?;
    match self.hooks.bucket_scope(option, UtcDateTime::now())? {
      None => Ok(option_bucket(option)),
      Some(scope) => Ok(vec![QuotaBucketKey::Account {
        provider: H::PROVIDER_ID.to_string(),
        account: label.to_string(),
        scope,
      }]),
    }
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    Self::check_main(label)?;
    let Some(reading) = self.hooks.last_reading(option, now)? else { return Ok(None) };
    let scope = reading.scope;
    Ok(Some(AccountUsageReading {
      sampled_at: Some(reading.sampled),
      windows: quota_windows(&reading.windows, reading.sampled, now, |_| scope.clone())?,
      last_event_at: None,
      // The reading came from the login itself, so the login was present when it was read.
      credentials_present: true,
      token_ttl_seconds: None,
    }))
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    Self::check_main(label)?;
    Ok(Env::new())
  }
}
