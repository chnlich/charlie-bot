//! The antigravity option fields of a `backends.options[]` entry: the one login the option runs on.

use charliebot_core::accounts::ACCOUNT_KEY;
use charliebot_core::backend_types;
use charliebot_core::config::OptionField;
use charliebot_core::config::OptionFieldDefault;
use charliebot_services::option_model::{self, UnknownOptionFieldStyle};
use serde_yaml::Mapping;

/// The backend type this package registers: the `type` a `backends.options` entry names, and the key `SCHEMA` below
/// is registered under.
pub const TYPE_NAME: &str = backend_types::ANTIGRAVITY;

/// Every key an `antigravity` option may carry.
const FIELDS: &[OptionField] = &[OptionField::field(ACCOUNT_KEY, OptionFieldDefault::Null)];

/// The fields `charliebot config get backends` renders: `account` renders only where an entry sets it.
pub const SCHEMA: &[OptionField] = FIELDS.split_at(1).1;

/// The parsed antigravity fields. `None` is the option's absence: the option then runs on the default `~/.gemini`
/// login.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AntigravityOptions {
  /// The `accounts.antigravity` label the option runs on; `None` runs on `~/.gemini`.
  pub account: Option<String>,
}

/// The validation of one backend option's antigravity fields at config load (`register_option_model`). The fields
/// parsed from one option's mapping. A key that is not an antigravity field fails.
pub fn parse(fields: &Mapping) -> Result<AntigravityOptions, String> {
  option_model::validate_field_names(fields, FIELDS, TYPE_NAME, UnknownOptionFieldStyle::Unknown)?;
  Ok(AntigravityOptions { account: option_model::optional_text(fields, TYPE_NAME, ACCOUNT_KEY)? })
}

/// The option model the registry runs over each `antigravity` entry at config load.
pub fn option_model(fields: &Mapping) -> Result<(), String> {
  parse(fields).map(|_| ())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn mapping(text: &str) -> Mapping {
    serde_yaml::from_str(text).unwrap()
  }

  #[test]
  fn parses_the_account_and_null_as_absent() {
    assert!(SCHEMA.is_empty());
    let options = parse(&mapping("account: second")).unwrap();
    assert_eq!(options, AntigravityOptions { account: Some("second".to_string()) });
    assert_eq!(parse(&mapping("account: null")).unwrap(), AntigravityOptions::default());
    assert_eq!(parse(&mapping("")).unwrap(), AntigravityOptions::default());
  }

  #[test]
  fn refuses_unknown_keys() {
    assert!(
      parse(&mapping("print_timeout: 2h"))
        .unwrap_err()
        .contains("unknown antigravity option field")
    );
  }
}
