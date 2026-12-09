//! The public entry of the `antigravity` package: its package label, its usage source and the two registrations that
//! `app/packages` and the tests call.

use std::sync::Arc;

use charliebot_agents::cli_base::CliHost;
use charliebot_registry::backend::{BackendLifecycle, BackendTraits, BackendTypeRegistration, ResumeStyle};
use charliebot_registry::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_registry::{Registry, RegistryError, registration_step};

use crate::account_provider::AntigravityAccounts;
use crate::factory::AntigravityFactory;
use crate::lifecycle::AntigravityLifecycle;
use crate::options::{self, TYPE_NAME};
use crate::usage_quota::{AntigravityQuotaAccount, AntigravityQuotaState, AntigravityUsageSource};

/// The ledger's source value and the usage page's card title for antigravity's usage.
pub const USAGE_SOURCE: &str = "Antigravity";

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.antigravity";

/// The `antigravity` package registration: its backend type and the usage source that attributes the type's usage.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  register_with_host(registry, registration_step(PACKAGE, CliHost::from_process())?)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut Registry, host: CliHost) -> Result<(), RegistryError> {
  let state = Arc::new(AntigravityQuotaState::default());
  let account = Arc::new(AntigravityQuotaAccount::new(host.clone(), Arc::clone(&state)));
  registry.backend_type(BackendTypeRegistration {
    type_name: TYPE_NAME,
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
    factory: Arc::new(AntigravityFactory::new(host)),
    lifecycle: Some(Arc::new(AntigravityLifecycle) as Arc<dyn BackendLifecycle>),
    translate_fallback: false,
  })?;
  registry.option_schema(TYPE_NAME, options::SCHEMA)?;
  registry.account_provider(TYPE_NAME, Arc::new(AntigravityAccounts::new(Arc::clone(&state))))?;
  registry.usage_source(UsageSource {
    name: USAGE_SOURCE,
    id_prefixes: &["antigravity-", "agy-"],
    run_logs_only: true,
    native_input: NativeInput::Exclusive,
    native_scope: NativeScope::Conversation,
    native_cache_read: NativeCacheRead::CacheReadInputTokens,
    implementation: Some(Arc::new(AntigravityUsageSource::new(account))),
  })?;
  registry.attribute_backend_type(TYPE_NAME, USAGE_SOURCE)
}
