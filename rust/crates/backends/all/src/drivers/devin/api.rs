//! The public entry of the `devin` package: its package label, its usage source and the two registrations that
//! `app/packages` and the tests call.

use std::sync::Arc;

use charliebot_agents::cli_base::CliHost;
use charliebot_registry::backend::{BackendTraits, BackendTypeRegistration, ResumeStyle};
use charliebot_registry::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_registry::{Registry, RegistryError, registration_step};

use crate::drivers::devin::account_provider::DevinLogin;
use crate::drivers::devin::factory::DevinFactory;
use crate::drivers::devin::options;
use crate::drivers::devin::usage_quota::{DevinQuotaAccount, DevinQuotaState, DevinUsageSource};
use crate::shared::accounts::SingleLoginProvider;

/// The ledger's source value and the usage page's card title for devin's usage.
pub const USAGE_SOURCE: &str = "Devin";

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.devin";

/// The registration of the `devin` type and the Devin usage source, which attributes the type's usage.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  register_with_host(registry, registration_step(PACKAGE, CliHost::from_process())?)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut Registry, host: CliHost) -> Result<(), RegistryError> {
  let state = Arc::new(DevinQuotaState::default());
  let account = Arc::new(DevinQuotaAccount::new(
    Arc::clone(&state),
    host.home.join(".local/share/devin/credentials.toml"),
    host.clone(),
  ));
  registry.backend_type(BackendTypeRegistration {
    type_name: "devin",
    traits: BackendTraits {
      resume: ResumeStyle::NativeId,
      restart_reattach: true,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
    },
    option_model: options::option_model,
    factory: Arc::new(DevinFactory::new(host)),
    lifecycle: None,
    translate_fallback: false,
  })?;
  registry.option_schema("devin", options::SCHEMA)?;
  registry.account_provider("devin", Arc::new(SingleLoginProvider::new(DevinLogin::new(Arc::clone(&state)))))?;
  registry.usage_source(UsageSource {
    name: USAGE_SOURCE,
    id_prefixes: &["devin-"],
    run_logs_only: true,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CacheReadInputTokens,
    implementation: Some(Arc::new(DevinUsageSource::new(account))),
  })?;
  registry.attribute_backend_type("devin", USAGE_SOURCE)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;

  use super::*;

  /// The Devin registration over a synthetic host. The host path holds no credentials file.
  fn register_synthetic(registry: &mut Registry) -> Result<(), RegistryError> {
    let host = CliHost { path: String::new(), home: PathBuf::from("/synthetic/home") };
    register_with_host(registry, host)
  }

  #[test]
  fn quota_account_is_listed_only_when_an_option_draws_on_devin() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = Registry::new();
    registry.register_package(PACKAGE, register_synthetic).unwrap();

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
