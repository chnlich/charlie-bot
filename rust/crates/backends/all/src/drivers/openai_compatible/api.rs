//! The public entry of the `openai_compatible` package: its package label and the registration that
//! `app/wiring` calls.

use std::sync::Arc;

use charliebot_core::backend_types;
use charliebot_services::backend::{
  BackendLifecycle, BackendTraits, ResumeStyle, ReviewImageReads,
};
use charliebot_services::{HookError, RuntimeHooks};

use crate::drivers::claude_code::USAGE_SOURCE;
use crate::drivers::claude_code::claude_lifecycle::ClaudeCliLifecycle;

use crate::drivers::openai_compatible::anthropic_proxy;
use crate::drivers::openai_compatible::factory::OpenAiCompatibleFactory;
use crate::drivers::openai_compatible::options::{self, CcOpenAiOption};
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.openai_compatible";

/// The registration of the proxy route, the `cc-openai-compatible` type and its usage attribution.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(anthropic_proxy::router, anthropic_proxy::matches)?;
  register_type(
    registry,
    TypeRegistration {
      type_name: backend_types::CC_OPENAI_COMPATIBLE,
      traits: BackendTraits {
        review_image_reads: ReviewImageReads::ReadTool { per_option: true },
        // The switch helper's scan reads this line from the source; see `default_traits`.
        restart_reattach: true,
        ..default_traits(ResumeStyle::CliFlag)
      },
      option_model: |fields| CcOpenAiOption::from_fields(fields).map(|_| ()),
      schema: options::SCHEMA,
      factory: Arc::new(OpenAiCompatibleFactory),
      lifecycle: Some(Arc::new(ClaudeCliLifecycle) as Arc<dyn BackendLifecycle>),
      translate_fallback: false,
      account_provider: None,
      usage_resolver: None,
      usage: Usage::Attributed(USAGE_SOURCE),
    },
  )
}
