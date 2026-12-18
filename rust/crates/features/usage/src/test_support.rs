//! The fixtures the usage crate's tests share: the usage sources the server registers, and a feature context over a
//! home.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use charliebot_core::config::CONFIG_FILENAME;
use charliebot_services::backend::Env;
use charliebot_services::test_home::features_at;
use charliebot_services::usage::{NativeCacheRead, UsageSource};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};

/// The usage sources in the order the server registers them: Claude Code, Codex, opencode, Antigravity, CLC and
/// Devin. The config types and id prefixes are the ones the backend packages declare.
pub fn register_sources(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.usage_source(UsageSource {
    name: "Claude Code",
    id_prefixes: &["claude-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: charliebot_services::usage::NativeInput::Inclusive,
    native_scope: charliebot_services::usage::NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("cc-claude", "Claude Code")?;
  registry.usage_source(UsageSource {
    name: "Codex",
    id_prefixes: &["codex-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: charliebot_services::usage::NativeInput::Inclusive,
    native_scope: charliebot_services::usage::NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("codex", "Codex")?;
  registry.usage_source(UsageSource {
    name: "opencode",
    id_prefixes: &["opencode-", "oc-"],
    ids_by_config: false,
    run_logs_only: false,
    native_input: charliebot_services::usage::NativeInput::Inclusive,
    native_scope: charliebot_services::usage::NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("opencode", "opencode")?;
  registry.usage_source(UsageSource {
    name: "Antigravity",
    id_prefixes: &["antigravity-", "agy-"],
    ids_by_config: false,
    run_logs_only: true,
    native_input: charliebot_services::usage::NativeInput::Exclusive,
    native_scope: charliebot_services::usage::NativeScope::Conversation,
    native_cache_read: NativeCacheRead::CacheReadInputTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("antigravity", "Antigravity")?;
  registry.usage_source(UsageSource {
    name: "CLC",
    id_prefixes: &["charlie-code-", "clc-"],
    ids_by_config: false,
    run_logs_only: true,
    native_input: charliebot_services::usage::NativeInput::Inclusive,
    native_scope: charliebot_services::usage::NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("charlie-code", "CLC")?;
  registry.usage_source(UsageSource {
    name: "Devin",
    id_prefixes: &["devin-"],
    ids_by_config: true,
    run_logs_only: true,
    native_input: charliebot_services::usage::NativeInput::Inclusive,
    native_scope: charliebot_services::usage::NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CacheReadInputTokens,
    implementation: None,
  })?;
  registry.attribute_backend_type("devin", "Devin")?;
  Ok(())
}

/// A registry holding the sources of [`register_sources`].
pub fn registry() -> RuntimeHooks {
  let mut registry = RuntimeHooks::new();
  registry.install_package("test.usage_sources", register_sources).expect("the sources register");
  registry
}

/// The feature context over `home`, with the checkout at `repo_root`: the same home as `feature_context`.
pub fn feature_context_at(
  home: &Path,
  repo_root: &Path,
  registry: RuntimeHooks,
) -> Arc<FeatureContext> {
  fs::create_dir_all(home).expect("the home directory is created");
  fs::write(home.join(CONFIG_FILENAME), "backends:\n  options: []\n")
    .expect("the config is written");
  features_at(home, repo_root, Env::new(), Arc::new(registry))
}
