//! The opencode backend package: its shared server, session backend, usage source and snapshot reading limits.

mod account_provider;
pub(crate) mod backend;
mod entry;
mod opencode_limits;
mod options;
mod protocol;
pub mod relay;
pub(crate) mod server;
mod sqlite;
pub mod usage_logs;
mod usage_quota;
pub mod usage_sweep;

#[cfg(test)]
mod test_store;

#[cfg(test)]
mod backend_tests;

pub use backend::{OpenCodeBackend, OpenCodeTranslator};
pub use entry::{PACKAGE, register, register_usage_source};
pub use options::OpenCodeOption;
pub use protocol::reject_permission;
pub use server::{
  OpenCodeHost, OpenCodeProgram, OpenCodeServer, OpenCodeServerPool, ServerTimeouts, Turn,
  headless_config,
};
pub use usage_logs::USAGE_SOURCE;

#[cfg(test)]
pub(crate) mod tests {
  use std::path::PathBuf;

  use charliebot_services::usage::{SNAPSHOT_READING_KIND, UsageOps};
  use charliebot_services::{HookError, RuntimeHooks};

  use super::*;
  use crate::drivers::opencode::entry::{register_backend_type, register_source};

  pub(super) fn register_synthetic(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    let host = OpenCodeHost::with_program(
      PathBuf::from("/synthetic/opencode/bin/opencode"),
      Vec::new(),
      PathBuf::from("/synthetic/opencode/bin/opencode"),
      PathBuf::from("/synthetic/repo"),
      PathBuf::from("/synthetic/home"),
      charliebot_services::backend::Env::new(),
    );
    register_backend_type(registry, host, ServerTimeouts::default())?;
    register_source(
      registry,
      PathBuf::from("/synthetic/home/opencode/data/opencode/opencode.db"),
      PathBuf::from("/synthetic/proc"),
    )?;
    registry.reading_limits(SNAPSHOT_READING_KIND, opencode_limits::snapshot_reading_limits)
  }

  #[test]
  fn config_loads_extra_body_on_an_endpoint_and_an_opencode_option() {
    use std::fs;

    use charliebot_services::backend::{BackendFactory, Env, LaunchArgs};
    use serde_json::{Value as JsonValue, json};

    use crate::drivers::anthropic_compatible;
    use crate::drivers::claude_code::GATEWAY_EXTRA_BODY_ENV;

    use super::options::model_overrides_config;

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
      home.join("config.yaml"),
      concat!(
        "backends:\n",
        "  options:\n",
        "    - id: endpoint\n",
        "      label: Endpoint\n",
        "      type: cc-anthropic-compatible\n",
        "      model: synthetic/model-1\n",
        "      api_base: http://localhost:8123/api/anthropic-proxy\n",
        "      context_window: 409600\n",
        "      extra_body:\n",
        "        cache:\n",
        "          no-store: true\n",
        "          no-cache: true\n",
        "    - id: oc\n",
        "      label: Opencode\n",
        "      type: opencode\n",
        "      model: fakeprov/fake-model\n",
        "      extra_body:\n",
        "        cache:\n",
        "          no-store: true\n",
        "          no-cache: true\n",
      ),
    )
    .unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package("backends.opencode", register_synthetic).unwrap();
    registry
      .install_package("backends.anthropic_compatible", anthropic_compatible::register)
      .unwrap();
    let cfg = registry.load_config(&home).unwrap();
    let extra_body = json!({"cache": {"no-store": true, "no-cache": true}});

    let endpoint = cfg
      .backends
      .options
      .iter()
      .find(|option| option.backend_type == "cc-anthropic-compatible")
      .unwrap();
    let backend = anthropic_compatible::factory::AnthropicCompatibleFactory
      .build(Some(endpoint), &cfg, LaunchArgs::default())
      .unwrap();
    let env = backend.prepare_env(Env::new()).unwrap();
    assert_eq!(
      serde_json::from_str::<JsonValue>(&env[GATEWAY_EXTRA_BODY_ENV]).unwrap(),
      extra_body
    );

    let opencode =
      cfg.backends.options.iter().find(|option| option.backend_type == "opencode").unwrap();
    let config = model_overrides_config(std::slice::from_ref(opencode)).unwrap();
    assert_eq!(config["providers"]["fakeprov"]["models"]["fake-model"]["body"], extra_body);
  }

  #[test]
  fn registration_matches_the_usage_source() {
    // The name, id prefixes and run_logs_only of the opencode source, and the attribution of the
    // opencode backend type.
    let mut registry = RuntimeHooks::new();
    registry.install_package("backends.opencode", register_synthetic).unwrap();

    let source = registry.usage_source_for("opencode").unwrap().unwrap();
    assert_eq!(source.name, USAGE_SOURCE);
    assert_eq!(source.id_prefixes, &["opencode-", "oc-"]);
    assert!(!source.run_logs_only);
    assert_eq!(
      source.implementation.as_ref().unwrap().ops(),
      UsageOps {
        logs: true,
        read: true,
        live_cli_sessions: false,
        quota_accounts: true,
        sweep: true
      }
    );
  }

  #[test]
  fn quota_account_is_listed_only_when_an_option_draws_on_opencode() {
    use std::fs;

    let root = tempfile::tempdir().unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package("backends.opencode", register_synthetic).unwrap();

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
        "    - id: oc\n",
        "      label: Opencode\n",
        "      type: opencode\n",
        "      model: fakeprov/fake-model\n",
      ),
    )
    .unwrap();
    let cfg = registry.load_config(&with).unwrap();
    let accounts = registry.quota_accounts(&cfg).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].provider(), "opencode");
  }
}
