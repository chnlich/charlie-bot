//! The public entry of the `gemini` package: its package label and the two registrations that `app/wiring` and the
//! tests call.

use std::sync::Arc;

use charliebot_agents::cli_base::CliHost;
use charliebot_services::backend::{BackendTraits, ResumeStyle};
use charliebot_services::option_model::no_fields;
use charliebot_services::{HookError, RuntimeHooks, registration_step};
use serde_yaml::Mapping;

use crate::drivers::gemini::factory::GeminiFactory;
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The option model of the `gemini` type: it has no type-specific field, so every key of its option is refused.
fn option_model(fields: &Mapping) -> Result<(), String> {
  no_fields(fields, "gemini")
}

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.gemini";

/// The registration of the `gemini` type and the two legacy credential keys. It names no usage source.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register_with_host(registry, registration_step(CliHost::from_process())?)
}

/// [`register`] over an explicit host.
pub fn register_with_host(registry: &mut RuntimeHooks, host: CliHost) -> Result<(), HookError> {
  register_type(
    registry,
    TypeRegistration {
      type_name: "gemini",
      traits: BackendTraits {
        // The switch helper's scan reads this line from the source; see `default_traits`.
        restart_reattach: true,
        // Each prompt carries the instructions framed in.
        worker_resume_reloads_instructions: true,
        ..default_traits(ResumeStyle::NativeId)
      },
      option_model,
      schema: &[],
      factory: Arc::new(GeminiFactory::new(host)),
      lifecycle: None,
      translate_fallback: false,
      account_provider: None,
      usage_resolver: None,
      usage: Usage::None,
    },
  )?;
  registry.legacy_keys(&[
    ("credentials: gemini_api_key", "gemini.api_key"),
    ("credentials: gemini_model", "gemini.model"),
  ])
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_option_with_no_fields_is_accepted_and_any_field_is_refused() {
    assert!(option_model(&Mapping::new()).is_ok());
    let extra: Mapping = serde_yaml::from_str("effort: high\n").unwrap();
    assert_eq!(option_model(&extra).unwrap_err(), "unknown gemini option field \"effort\"");
  }
}
