//! The public entry of the `devin` package: its package label, its usage source and the two registrations that
//! `app/wiring` and the tests call.

use std::sync::Arc;

use charliebot_agents::cli_base::CliHost;
use charliebot_services::backend::{BackendLifecycle, BackendTraits, ResumeStyle};
use charliebot_services::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_services::{HookError, RuntimeHooks, registration_step};

use crate::drivers::devin::account_provider::DevinAccountProvider;
use crate::drivers::devin::factory::DevinFactory;
use crate::drivers::devin::lifecycle::DevinLifecycle;
use crate::drivers::devin::logins::{DevinLogins, check_login_labels};
use crate::drivers::devin::options;
use crate::drivers::devin::usage_quota::DevinUsageSource;
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The ledger's source value and the usage page's card title for devin's usage.
pub use charliebot_services::usage::DEVIN_SOURCE as USAGE_SOURCE;

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.devin";

/// The registration of the `devin` type and the Devin usage source, which attributes the type's usage.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_with_host(registry, registration_step(CliHost::from_process())?)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut RuntimeHooks, host: CliHost) -> Result<(), HookError> {
  let logins = Arc::new(DevinLogins::new(host.clone()));
  register_type(
    registry,
    TypeRegistration {
      type_name: "devin",
      traits: BackendTraits {
        // The switch helper's scan reads this line from the source; see `default_traits`.
        restart_reattach: true,
        // Each prompt carries the instructions framed in.
        worker_resume_reloads_instructions: true,
        ..default_traits(ResumeStyle::NativeId)
      },
      option_model: options::option_model,
      schema: options::SCHEMA,
      factory: Arc::new(DevinFactory::new(host)),
      lifecycle: Some(Arc::new(DevinLifecycle) as Arc<dyn BackendLifecycle>),
      translate_fallback: false,
      account_provider: Some(Arc::new(DevinAccountProvider::new(Arc::clone(&logins)))),
      usage_resolver: None,
      usage: Usage::Own(UsageSource {
        name: USAGE_SOURCE,
        id_prefixes: &["devin-"],
        // A devin option may take any id: its config id attributes through the type.
        ids_by_config: true,
        run_logs_only: true,
        native_input: NativeInput::Inclusive,
        native_scope: NativeScope::PerRun,
        native_cache_read: NativeCacheRead::CacheReadInputTokens,
        implementation: Some(Arc::new(DevinUsageSource::new(logins))),
      }),
    },
  )?;
  registry.config_check("check_login_labels", check_login_labels)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};

  use charliebot_core::config::CharlieBotConfig;

  use super::*;

  /// The Devin registration over a synthetic host. The host path holds no credentials file.
  fn register_synthetic(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    let host = CliHost { path: String::new(), home: PathBuf::from("/synthetic/home") };
    register_with_host(registry, host)
  }

  /// Load the config whose body is `config` from a fresh directory under `root`.
  fn load_config(
    registry: &RuntimeHooks,
    root: &Path,
    name: &str,
    config: &str,
  ) -> CharlieBotConfig {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.yaml"), config).unwrap();
    registry.load_config(&dir).unwrap()
  }

  #[test]
  fn quota_account_is_listed_only_when_an_option_draws_on_devin() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package(PACKAGE, register_synthetic).unwrap();

    let cfg = load_config(&registry, root.path(), "without", "backends:\n  options: []\n");
    assert!(registry.quota_accounts(&cfg).unwrap().is_empty());

    let cfg = load_config(
      &registry,
      root.path(),
      "with",
      concat!(
        "backends:\n",
        "  options:\n",
        "    - id: dv\n",
        "      label: Devin\n",
        "      type: devin\n",
        "      model: devin-model\n",
      ),
    );
    let accounts = registry.quota_accounts(&cfg).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider(), "devin");
    assert_eq!(accounts[0].label(), "main");
  }

  #[test]
  fn two_data_home_options_on_two_logins_are_two_accounts_labelled_by_their_directories() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package(PACKAGE, register_synthetic).unwrap();

    // The ids carry no `devin-` prefix, and each option names its own login directory.
    let cfg = load_config(
      &registry,
      root.path(),
      "two-logins",
      concat!(
        "backends:\n",
        "  options:\n",
        "    - id: swe-pro\n",
        "      label: Devin Pro\n",
        "      type: devin\n",
        "      model: swe-2-1-xhigh\n",
        "      data_home: /synthetic/login-a\n",
        "    - id: swe-flash\n",
        "      label: Devin Flash\n",
        "      type: devin\n",
        "      model: swe-2-flash-max\n",
        "      data_home: /synthetic/login-b\n",
      ),
    );
    let labels: Vec<String> = registry
      .quota_accounts(&cfg)
      .unwrap()
      .iter()
      .map(|account| account.label().to_string())
      .collect();
    assert_eq!(labels, ["login-a", "login-b"]);
  }

  #[test]
  fn options_may_share_one_login_but_two_logins_may_not_share_a_directory_name() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package(PACKAGE, register_synthetic).unwrap();

    let shared = load_config(
      &registry,
      root.path(),
      "shared",
      concat!(
        "backends:\n",
        "  options:\n",
        "    - id: swe-pro\n",
        "      label: Devin Pro\n",
        "      type: devin\n",
        "      model: swe-2-1-xhigh\n",
        "      data_home: /synthetic/login-a\n",
        "    - id: swe-flash\n",
        "      label: Devin Flash\n",
        "      type: devin\n",
        "      model: swe-2-flash-max\n",
        "      data_home: /synthetic/login-a\n",
      ),
    );
    assert_eq!(registry.quota_accounts(&shared).unwrap().len(), 1);

    let clash = root.path().join("clash");
    fs::create_dir_all(&clash).unwrap();
    fs::write(
      clash.join("config.yaml"),
      concat!(
        "backends:\n",
        "  options:\n",
        "    - id: swe-pro\n",
        "      label: Devin Pro\n",
        "      type: devin\n",
        "      model: swe-2-1-xhigh\n",
        "      data_home: /synthetic/a/login\n",
        "    - id: swe-flash\n",
        "      label: Devin Flash\n",
        "      type: devin\n",
        "      model: swe-2-flash-max\n",
        "      data_home: /synthetic/b/login\n",
      ),
    )
    .unwrap();
    match registry.load_config(&clash) {
      Ok(_) => panic!("two logins with one label must fail the load"),
      Err(error) => assert!(error.0.contains("both would be labelled \"login\""), "{error}"),
    }
  }
}
