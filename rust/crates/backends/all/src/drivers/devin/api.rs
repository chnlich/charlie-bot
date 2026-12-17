//! The public entry of the `devin` package: its package label, its usage source and the two registrations that
//! `app/wiring` and the tests call.

use std::sync::Arc;

use charliebot_agents::cli_base::CliHost;
use charliebot_services::backend::{BackendTraits, ResumeStyle};
use charliebot_services::option_model::no_fields;
use charliebot_services::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_services::{HookError, RuntimeHooks, registration_step};
use serde_yaml::Mapping;

use crate::drivers::devin::account_provider::DevinLogin;
use crate::drivers::devin::factory::DevinFactory;
use crate::drivers::devin::usage_quota::{DevinQuotaAccount, DevinQuotaState, DevinUsageSource};
use crate::shared::accounts::SingleLoginProvider;
use crate::shared::quota::PanelAccount;
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The option model of the `devin` type: it has no type-specific field, so every key of its option is refused.
fn option_model(fields: &Mapping) -> Result<(), String> {
  no_fields(fields, "devin")
}

/// The ledger's source value and the usage page's card title for devin's usage.
pub const USAGE_SOURCE: &str = "Devin";

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.devin";

/// The registration of the `devin` type and the Devin usage source, which attributes the type's usage.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_with_host(registry, registration_step(CliHost::from_process())?)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut RuntimeHooks, host: CliHost) -> Result<(), HookError> {
  let state = Arc::new(DevinQuotaState::default());
  let account = Arc::new(PanelAccount(DevinQuotaAccount::new(
    Arc::clone(&state),
    host.home.join(".local/share/devin/credentials.toml"),
    host.clone(),
  )));
  register_type(
    registry,
    TypeRegistration {
      type_name: "devin",
      traits: BackendTraits {
        // The switch helper's scan reads this line from the source; see `default_traits`.
        restart_reattach: true,
        ..default_traits(ResumeStyle::NativeId)
      },
      option_model,
      schema: &[],
      factory: Arc::new(DevinFactory::new(host)),
      lifecycle: None,
      translate_fallback: false,
      account_provider: Some(Arc::new(SingleLoginProvider::new(DevinLogin::new(Arc::clone(
        &state,
      ))))),
      usage_resolver: None,
      usage: Usage::Own(UsageSource {
        name: USAGE_SOURCE,
        id_prefixes: &["devin-"],
        run_logs_only: true,
        native_input: NativeInput::Inclusive,
        native_scope: NativeScope::PerRun,
        native_cache_read: NativeCacheRead::CacheReadInputTokens,
        implementation: Some(Arc::new(DevinUsageSource::new(account))),
      }),
    },
  )
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;

  use super::*;

  #[test]
  fn an_option_with_no_fields_is_accepted_and_any_field_is_refused() {
    assert!(option_model(&Mapping::new()).is_ok());
    let extra: Mapping = serde_yaml::from_str("effort: high\n").unwrap();
    assert_eq!(option_model(&extra).unwrap_err(), "unknown devin option field \"effort\"");
  }

  /// The Devin registration over a synthetic host. The host path holds no credentials file.
  fn register_synthetic(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    let host = CliHost { path: String::new(), home: PathBuf::from("/synthetic/home") };
    register_with_host(registry, host)
  }

  #[test]
  fn quota_account_is_listed_only_when_an_option_draws_on_devin() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package(PACKAGE, register_synthetic).unwrap();

    let without = root.path().join("without");
    fs::create_dir_all(&without).unwrap();
    let cfg = registry.load_config(&without).unwrap();
    assert!(registry.quota_accounts(&cfg).unwrap().is_empty());

    let with = root.path().join("with");
    fs::create_dir_all(&with).unwrap();
    fs::write(
      with.join("config.yaml"),
      concat!(
        "backends:\n",
        "  options:\n",
        "    - id: dv\n",
        "      label: Devin\n",
        "      type: devin\n",
        "      model: devin-model\n",
      ),
    )
    .unwrap();
    let cfg = registry.load_config(&with).unwrap();
    let accounts = registry.quota_accounts(&cfg).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider(), "devin");
  }
}
