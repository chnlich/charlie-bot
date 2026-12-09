//! The registered cc-claude option fields.

use charliebot_core::backend_types;
use charliebot_core::config::{OptionField, OptionFieldDefault};
use charliebot_registry::option_model::{self, UnknownOptionFieldStyle};
use serde_yaml::{Mapping, Value};

/// The `effort` key of a `backends.options[]` entry: the Claude Code `--effort` level. The Anthropic-compatible
/// backend launches `claude` too and reads the same field, so both backends import this name.
pub const EFFORT_KEY: &str = "effort";

/// The `account` key of a `backends.options[]` entry: the one `accounts.claude` login the option runs on. The option
/// is one account; a pool chooses between accounts by choosing among options.
pub const ACCOUNT_KEY: &str = "account";

/// The `enable_review_image_reads` key of a Claude Code backend option: whether its review runs may `Read` image and
/// PDF files. An endpoint that rejects image or document content blocks sets it false, and its review runs then
/// carry the deny rules. The cc-anthropic-compatible and cc-openai-compatible types declare it; a cc-claude option
/// reaches Anthropic's own API, which takes those blocks, so it has no such key.
pub const ENABLE_REVIEW_IMAGE_READS_KEY: &str = "enable_review_image_reads";

/// The value of an option that omits [`ENABLE_REVIEW_IMAGE_READS_KEY`]: its review runs read images and PDFs.
pub const ENABLE_REVIEW_IMAGE_READS_DEFAULT: bool = true;

/// The `cc-claude` option's type-specific fields in `CcClaudeBackend`'s declaration order, each with the value the
/// option model holds when an entry omits it. `charliebot config get backends` renders them.
pub const SCHEMA: &[OptionField] = &[
  OptionField::field(ACCOUNT_KEY, OptionFieldDefault::Null),
  OptionField::field(EFFORT_KEY, OptionFieldDefault::Null),
  OptionField::field("fast_mode", OptionFieldDefault::Bool(false)),
];

/// Validate the cc-claude-only fields of one backend option.
pub fn option_model(fields: &Mapping) -> Result<(), String> {
  option_model::validate_field_names(fields, SCHEMA, backend_types::CC_CLAUDE, UnknownOptionFieldStyle::Unknown)?;
  optional_text(fields, EFFORT_KEY)?;
  optional_text(fields, ACCOUNT_KEY)?;
  fast_mode(fields)?;
  Ok(())
}

/// The string value of the cc-claude option field `name`, read by the registry's reader under the cc-claude type name.
pub(crate) fn optional_text(fields: &Mapping, name: &str) -> Result<Option<String>, String> {
  option_model::optional_text(fields, backend_types::CC_CLAUDE, name)
}

/// The login label the option names, when it names one.
pub(crate) fn account(fields: &Mapping) -> Result<Option<String>, String> {
  optional_text(fields, ACCOUNT_KEY)
}

pub(crate) fn fast_mode(fields: &Mapping) -> Result<bool, String> {
  match fields.get(Value::String("fast_mode".to_string())) {
    None => Ok(false),
    Some(Value::Bool(value)) => Ok(*value),
    Some(_) => Err("cc-claude option fast_mode must be a boolean".to_string()),
  }
}

/// Whether the option's review runs may read image and PDF files: the flag when the entry sets it, else
/// [`ENABLE_REVIEW_IMAGE_READS_DEFAULT`]. `backend_type` names the type in the refusal.
pub fn enable_review_image_reads(fields: &Mapping, backend_type: &str) -> Result<bool, String> {
  match fields.get(ENABLE_REVIEW_IMAGE_READS_KEY) {
    None => Ok(ENABLE_REVIEW_IMAGE_READS_DEFAULT),
    Some(Value::Bool(value)) => Ok(*value),
    Some(_) => Err(format!("{backend_type} option {ENABLE_REVIEW_IMAGE_READS_KEY} must be a boolean")),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fields(text: &str) -> Mapping {
    serde_yaml::from_str(text).expect("the fixture is YAML")
  }

  #[test]
  fn review_image_reads_is_true_unless_the_option_sets_a_boolean() {
    let read = |text: &str| enable_review_image_reads(&fields(text), backend_types::CC_ANTHROPIC_COMPATIBLE);
    assert_eq!(read("effort: high\n"), Ok(true));
    assert_eq!(read("enable_review_image_reads: false\n"), Ok(false));
    assert_eq!(read("enable_review_image_reads: true\n"), Ok(true));
    assert_eq!(
      read("enable_review_image_reads: \"no\"\n").unwrap_err(),
      "cc-anthropic-compatible option enable_review_image_reads must be a boolean"
    );
  }

  #[test]
  fn a_cc_claude_option_refuses_the_review_image_reads_key_by_name() {
    let error = option_model(&fields("enable_review_image_reads: false\n")).unwrap_err();
    assert!(error.contains(ENABLE_REVIEW_IMAGE_READS_KEY), "{error}");
  }

  #[test]
  fn a_launcher_or_host_key_fails_the_option_model_by_name() {
    for key in ["cli_binary", "host_auth_alias"] {
      let error = option_model(&fields(&format!("effort: high\n{key}: x\n"))).unwrap_err();
      assert!(error.contains(key), "{error}");
    }
  }

  #[test]
  fn a_text_field_that_is_not_a_string_fails_the_option_model_by_name() {
    let error = option_model(&fields("effort: 3\n")).unwrap_err();
    assert_eq!(error, "cc-claude option effort must be a string or null");
    option_model(&fields("effort: high\n")).expect("a string or an unset field passes");
  }

  #[test]
  fn unsupported_option_fields_fail_the_option_model() {
    let error = option_model(&fields("effort: high\nunsupported: alpha\n")).unwrap_err();
    assert!(error.contains("unsupported"), "{error}");
  }
}
