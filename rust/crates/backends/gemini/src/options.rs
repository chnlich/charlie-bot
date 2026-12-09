//! The gemini option model. The type names no field of its own, so every key of its option is refused.

use charliebot_core::config::OptionField;
use serde_yaml::Mapping;

/// The `gemini` option's type-specific fields: none, as `GeminiBackend` names none.
pub const SCHEMA: &[OptionField] = &[];

/// The option check for a type with no fields: an empty option is accepted and any other key is refused.
pub fn option_model(fields: &Mapping) -> Result<(), String> {
  charliebot_registry::option_model::no_fields(fields, "gemini")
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
