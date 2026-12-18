//! The public entry of the `charlie-code` package: its package label, its backend type name, its usage source and
//! the two registrations that `app/wiring` and the tests call.

use std::sync::Arc;

use charliebot_core::backend_types;
use charliebot_services::backend::{BackendTraits, ResumeStyle, ReviewImageReads};
use charliebot_services::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_services::{HookError, RuntimeHooks, registration_step};

use charliebot_agents::cli_base::CliHost;

use crate::drivers::charlie_code::factory::CharlieCodeFactory;
use crate::drivers::charlie_code::lifecycle::{self, CharlieCodeLifecycle};
use crate::drivers::charlie_code::options::{self, CharlieCodeOption};
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The ledger's source value and the usage page's card title for Charlie Code's usage.
pub const USAGE_SOURCE: &str = "CLC";

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.charlie_code";

/// The backend type this package registers: the `type` a `backends.options` entry names.
pub const TYPE_NAME: &str = backend_types::CHARLIE_CODE;

/// The registration of the `charlie-code` type and the CLC usage source, which attributes the type's usage.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_with_host(registry, registration_step(CliHost::from_process())?)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut RuntimeHooks, host: CliHost) -> Result<(), HookError> {
  let sessions_dir = lifecycle::sessions_dir(&host);
  register_type(
    registry,
    TypeRegistration {
      type_name: TYPE_NAME,
      traits: BackendTraits {
        restart_reattach: true,
        resume_reloads_instructions: false,
        review_image_reads: ReviewImageReads::None,
        ..default_traits(ResumeStyle::NativeId)
      },
      option_model: |fields| CharlieCodeOption::from_fields(fields).map(|_| ()),
      schema: options::SCHEMA,
      factory: Arc::new(CharlieCodeFactory::new(host)),
      lifecycle: Some(Arc::new(CharlieCodeLifecycle::new(sessions_dir))),
      translate_fallback: false,
      account_provider: None,
      usage_resolver: None,
      usage: Usage::Own(UsageSource {
        name: USAGE_SOURCE,
        id_prefixes: &["charlie-code-", "clc-"],
        ids_by_config: false,
        run_logs_only: true,
        native_input: NativeInput::Inclusive,
        native_scope: NativeScope::PerRun,
        native_cache_read: NativeCacheRead::CachedTokens,
        implementation: None,
      }),
    },
  )
}
