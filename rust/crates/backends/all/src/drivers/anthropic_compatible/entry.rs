//! The backend package's registration: the `cc-anthropic-compatible` backend type with its option schema, reading
//! limits and usage attribution.

use std::sync::Arc;

use crate::drivers::claude_code::claude_lifecycle::ClaudeCliLifecycle;
use charliebot_services::backend::{
  BackendLifecycle, BackendTraits, ResumeStyle, ReviewImageReads,
};
use charliebot_services::usage::CLAUDE_READING_KIND;
use charliebot_services::{HookError, RuntimeHooks};

use crate::drivers::anthropic_compatible::factory::AnthropicCompatibleFactory;
use crate::drivers::anthropic_compatible::options::{self, CcAnthropicCompatibleOption, TYPE_NAME};
use crate::drivers::anthropic_compatible::usage;
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.anthropic_compatible";

/// The `cc-anthropic-compatible` type's registration: its backend type, option schema, reading limits, host alias and
/// usage attribution.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_type(
    registry,
    TypeRegistration {
      type_name: TYPE_NAME,
      traits: BackendTraits {
        review_image_reads: ReviewImageReads::ReadTool { per_option: true },
        // The switch helper's scan reads this line from the source; see `default_traits`.
        restart_reattach: true,
        ..default_traits(ResumeStyle::CliFlag)
      },
      option_model: |fields| CcAnthropicCompatibleOption::from_fields(fields).map(|_| ()),
      schema: options::SCHEMA,
      factory: Arc::new(AnthropicCompatibleFactory),
      lifecycle: Some(Arc::new(ClaudeCliLifecycle) as Arc<dyn BackendLifecycle>),
      translate_fallback: false,
      account_provider: None,
      usage_resolver: None,
      usage: Usage::Attributed(crate::drivers::claude_code::USAGE_SOURCE),
    },
  )?;
  registry.backend_reading_limits(TYPE_NAME, CLAUDE_READING_KIND, usage::claude_reading_limits)
}
