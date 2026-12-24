//! The public entry of the `codex` package: its package label and the two registrations that `app/wiring` and the
//! tests call.

use std::sync::Arc;

use charliebot_core::backend_types;
use charliebot_services::backend::{BackendTraits, ResumeStyle, ReviewImageReads};
use charliebot_services::usage::{NativeCacheRead, NativeInput, NativeScope, UsageSource};
use charliebot_services::{HookError, RuntimeHooks, registration_step};

use crate::drivers::codex::REVIEW_VIEWS;
use crate::drivers::codex::account_provider::CodexLogin;
use crate::drivers::codex::factory::CodexFactory;
use crate::drivers::codex::host::{CodexHost, codex_home};
use crate::drivers::codex::lifecycle::CodexLifecycle;
use crate::drivers::codex::options;
use crate::drivers::codex::resolver;
use crate::drivers::codex::rollout;
use crate::drivers::codex::usage_logs::{CodexLogs, USAGE_SOURCE};
use crate::shared::accounts::SingleLoginProvider;
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.codex";

/// The registration of the codex backend type, its usage resolver, its usage source, and the source's attribution.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let host = registration_step(CodexHost::from_process())?;
  register_with_host(registry, &host)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut RuntimeHooks, host: &CodexHost) -> Result<(), HookError> {
  let sessions_dir = codex_home(host).join(rollout::CODEX_SESSIONS_DIR_NAME);
  let codex_home_dir = codex_home(host);
  register_type(
    registry,
    TypeRegistration {
      type_name: backend_types::CODEX,
      traits: BackendTraits {
        review_image_reads: ReviewImageReads::ViewImage(REVIEW_VIEWS),
        restart_reattach: true,
        family_prefix: Some("codex"),
        compact_hint: Some(
          "codex only compacts automatically — tune model_auto_compact_token_limit",
        ),
        ..default_traits(ResumeStyle::NativeId)
      },
      option_model: |fields| options::parse(fields).map(|_| ()),
      schema: options::SCHEMA,
      factory: Arc::new(CodexFactory::new(host.clone())),
      lifecycle: Some(Arc::new(CodexLifecycle::new(sessions_dir.clone()))),
      translate_fallback: false,
      account_provider: Some(Arc::new(SingleLoginProvider::new(CodexLogin::new(sessions_dir)))),
      usage_resolver: Some(Arc::new(move |usage_host| {
        resolver::usage_resolver(codex_home_dir.clone(), usage_host)
      })),
      usage: Usage::Own(UsageSource {
        name: USAGE_SOURCE,
        id_prefixes: &["codex-"],
        ids_by_config: false,
        run_logs_only: false,
        native_input: NativeInput::Inclusive,
        native_scope: NativeScope::PerRun,
        native_cache_read: NativeCacheRead::CachedTokens,
        implementation: Some(Arc::new(CodexLogs::new(codex_home(host)))),
      }),
    },
  )
}
