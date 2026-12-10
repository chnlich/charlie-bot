//! The public entry of the `openai_compatible` package: its package label and the registration that
//! `app/packages` calls.

use std::sync::Arc;

use charliebot_core::backend_types;
use charliebot_registry::backend::{BackendLifecycle, BackendTraits, ResumeStyle};
use charliebot_registry::{Registry, RegistryError};

use crate::drivers::claude_code::USAGE_SOURCE;
use crate::drivers::claude_code::claude_lifecycle::ClaudeCliLifecycle;

use crate::drivers::openai_compatible::anthropic_proxy;
use crate::drivers::openai_compatible::factory::OpenAiCompatibleFactory;
use crate::drivers::openai_compatible::options;
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.openai_compatible";

/// The registration of the proxy route, the `cc-openai-compatible` type and its usage attribution.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.router(anthropic_proxy::router, anthropic_proxy::matches)?;
  register_type(
    registry,
    TypeRegistration {
      type_name: backend_types::CC_OPENAI_COMPATIBLE,
      traits: BackendTraits {
        // The switch helper's scan reads this line from the source; see `default_traits`.
        restart_reattach: true,
        ..default_traits(ResumeStyle::CliFlag)
      },
      option_model: |fields| options::CcOpenAiOption::from_fields(fields).map(|_| ()),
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
