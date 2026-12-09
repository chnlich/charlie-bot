//! The public entry of the `codex` package: its package label and the two registrations that `app/packages` and the
//! tests call.

use std::sync::Arc;

use charliebot_core::backend_types;
use charliebot_registry::backend::{BackendTraits, BackendTypeRegistration, ResumeStyle};
use charliebot_registry::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_registry::{Registry, RegistryError, registration_step};

use crate::drivers::codex::account_provider::CodexLogin;
use crate::drivers::codex::factory::CodexFactory;
use crate::drivers::codex::host::{CodexHost, codex_home};
use crate::drivers::codex::options;
use crate::drivers::codex::resolver;
use crate::drivers::codex::rollout;
use crate::drivers::codex::usage_logs::{CodexLogs, USAGE_SOURCE};
use crate::shared::accounts::SingleLoginProvider;

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.codex";

/// The registration of the codex backend type, its usage resolver, its usage source, and the source's attribution.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  let host = registration_step(PACKAGE, CodexHost::from_process())?;
  register_with_host(registry, &host)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut Registry, host: &CodexHost) -> Result<(), RegistryError> {
  registry.backend_type(BackendTypeRegistration {
    type_name: backend_types::CODEX,
    traits: BackendTraits {
      resume: ResumeStyle::NativeId,
      restart_reattach: true,
      preassigned_session_id: false,
      family_prefix: Some("codex"),
      manual_compact: false,
      compact_hint: Some("codex only compacts automatically — tune model_auto_compact_token_limit"),
      resume_reloads_instructions: true,
    },
    option_model: options::option_model,
    factory: Arc::new(CodexFactory::new(host.clone())),
    lifecycle: None,
    translate_fallback: false,
  })?;
  registry.option_schema(backend_types::CODEX, options::SCHEMA)?;
  let sessions_dir = codex_home(host).join(rollout::CODEX_SESSIONS_DIR_NAME);
  registry.account_provider(
    backend_types::CODEX,
    Arc::new(SingleLoginProvider::new(CodexLogin::new(sessions_dir.clone()))),
  )?;
  let codex_home_dir = codex_home(host);
  registry.usage_resolver(
    backend_types::CODEX,
    Arc::new(move |usage_host| resolver::usage_resolver(codex_home_dir.clone(), usage_host)),
  )?;
  registry.usage_source(UsageSource {
    name: USAGE_SOURCE,
    id_prefixes: &["codex-"],
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(CodexLogs::new(codex_home(host)))),
  })?;
  registry.attribute_backend_type(backend_types::CODEX, USAGE_SOURCE)?;
  Ok(())
}
