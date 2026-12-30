//! The public entry of the `antigravity` package: its package label, its usage source and the two registrations that
//! `app/wiring` and the tests call.

use std::sync::Arc;

use charliebot_agents::cli_base::CliHost;
use charliebot_services::backend::{BackendLifecycle, BackendTraits, ResumeStyle};
use charliebot_services::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_services::{HookError, RuntimeHooks, registration_step};

use crate::drivers::antigravity::account_provider::AntigravityAccounts;
use crate::drivers::antigravity::factory::AntigravityFactory;
use crate::drivers::antigravity::logins;
use crate::drivers::antigravity::options::{self, TYPE_NAME};
use crate::drivers::antigravity::usage_quota::{AntigravityQuotaStates, AntigravityUsageSource};
use crate::shared::gated_run_lifecycle::GatedRunLifecycle;
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The ledger's source value and the usage page's card title for antigravity's usage.
pub const USAGE_SOURCE: &str = "Antigravity";

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.antigravity";

/// The `antigravity` package registration: its backend type and the usage source that attributes the type's usage.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_with_host(registry, registration_step(CliHost::from_process())?)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut RuntimeHooks, host: CliHost) -> Result<(), HookError> {
  registry.config_check("check_antigravity_option_accounts", logins::check_option_accounts)?;
  let states = Arc::new(AntigravityQuotaStates::default());
  register_type(
    registry,
    TypeRegistration {
      type_name: TYPE_NAME,
      traits: BackendTraits {
        // The switch helper's scan reads this line from the source; see `default_traits`.
        restart_reattach: true,
        // Each prompt carries the instructions framed in.
        worker_resume_reloads_instructions: true,
        ..default_traits(ResumeStyle::NativeId)
      },
      option_model: options::option_model,
      schema: options::SCHEMA,
      factory: Arc::new(AntigravityFactory::new(host.clone())),
      lifecycle: Some(Arc::new(GatedRunLifecycle) as Arc<dyn BackendLifecycle>),
      translate_fallback: false,
      account_provider: Some(Arc::new(AntigravityAccounts::new(host.clone(), Arc::clone(&states)))),
      usage_resolver: None,
      usage: Usage::Own(UsageSource {
        name: USAGE_SOURCE,
        id_prefixes: &["antigravity-", "agy-"],
        ids_by_config: false,
        run_logs_only: true,
        native_input: NativeInput::Exclusive,
        native_scope: NativeScope::Conversation,
        native_cache_read: NativeCacheRead::CacheReadInputTokens,
        implementation: Some(Arc::new(AntigravityUsageSource::new(host, states))),
      }),
    },
  )
}
