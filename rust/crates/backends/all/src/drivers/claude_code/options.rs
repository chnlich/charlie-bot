//! The registered cc-claude option fields.

use charliebot_core::backend_types;
use charliebot_core::config::{CONTEXT_WINDOW_KEY, OptionField, OptionFieldDefault};
use charliebot_services::option_model::{self, UnknownOptionFieldStyle};
use serde_yaml::{Mapping, Value};

use crate::shared::options::flag;

/// The `effort` key of a `backends.options[]` entry: the Claude Code `--effort` level. The Anthropic-compatible
/// backend launches `claude` too and reads the same field, so both backends import this name.
pub const EFFORT_KEY: &str = "effort";

/// The `account` key of a `backends.options[]` entry: the one `accounts.claude` login the option runs on. The option
/// is one account; a pool chooses between accounts by choosing among options.
pub const ACCOUNT_KEY: &str = "account";

/// The smallest `context_window` an option may declare. Claude Code clamps a window below 100K to 100K with a warning,
/// so an option below it is refused at config load instead.
pub const MIN_CONTEXT_WINDOW: u64 = 100_000;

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
  OptionField::field(CONTEXT_WINDOW_KEY, OptionFieldDefault::Null),
  OptionField::field(EFFORT_KEY, OptionFieldDefault::Null),
  OptionField::field("fast_mode", OptionFieldDefault::Bool(false)),
];

/// Validate the cc-claude-only fields of one backend option.
pub fn option_model(fields: &Mapping) -> Result<(), String> {
  option_model::validate_field_names(fields, SCHEMA, backend_types::CC_CLAUDE, UnknownOptionFieldStyle::Unknown)?;
  optional_text(fields, EFFORT_KEY)?;
  optional_text(fields, ACCOUNT_KEY)?;
  context_window(fields, backend_types::CC_CLAUDE)?;
  fast_mode(fields)?;
  Ok(())
}

/// The `context_window` of a Claude option: the declared window in tokens, or `None` when the entry omits it or sets
/// null. A `cc-claude` option sets it to move its own runs off the default window, and a `cc-anthropic-compatible`
/// option requires it. Any other value is refused, naming `backend_type` and the key, and so is a window below
/// [`MIN_CONTEXT_WINDOW`].
pub fn context_window(fields: &Mapping, backend_type: &str) -> Result<Option<u64>, String> {
  match fields.get(CONTEXT_WINDOW_KEY) {
    None | Some(Value::Null) => Ok(None),
    Some(value) => match value.as_u64() {
      Some(window) if window >= MIN_CONTEXT_WINDOW => Ok(Some(window)),
      _ => {
        Err(format!("{backend_type} option {CONTEXT_WINDOW_KEY} must be an integer of at least {MIN_CONTEXT_WINDOW}"))
      }
    },
  }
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
  flag(fields, backend_types::CC_CLAUDE, "fast_mode", false)
}

/// Whether the option's review runs may read image and PDF files: the flag when the entry sets it, else
/// [`ENABLE_REVIEW_IMAGE_READS_DEFAULT`]. `backend_type` names the type in the refusal.
pub fn enable_review_image_reads(fields: &Mapping, backend_type: &str) -> Result<bool, String> {
  flag(fields, backend_type, ENABLE_REVIEW_IMAGE_READS_KEY, ENABLE_REVIEW_IMAGE_READS_DEFAULT)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::shared::options::fixture_fields;

  #[test]
  fn review_image_reads_is_true_unless_the_option_sets_a_boolean() {
    let read = |text: &str| enable_review_image_reads(&fixture_fields(text), backend_types::CC_ANTHROPIC_COMPATIBLE);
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
    let error = option_model(&fixture_fields("enable_review_image_reads: false\n")).unwrap_err();
    assert!(error.contains(ENABLE_REVIEW_IMAGE_READS_KEY), "{error}");
  }

  #[test]
  fn a_launcher_or_host_key_fails_the_option_model_by_name() {
    for key in ["cli_binary", "host_auth_alias"] {
      let error = option_model(&fixture_fields(&format!("effort: high\n{key}: x\n"))).unwrap_err();
      assert!(error.contains(key), "{error}");
    }
  }

  #[test]
  fn a_text_field_that_is_not_a_string_fails_the_option_model_by_name() {
    let error = option_model(&fixture_fields("effort: 3\n")).unwrap_err();
    assert_eq!(error, "cc-claude option effort must be a string or null");
    option_model(&fixture_fields("effort: high\n")).expect("a string or an unset field passes");
  }

  #[test]
  fn unsupported_option_fields_fail_the_option_model() {
    let error = option_model(&fixture_fields("effort: high\nunsupported: alpha\n")).unwrap_err();
    assert!(error.contains("unsupported"), "{error}");
  }

  #[test]
  fn context_window_is_unset_when_omitted_or_null_and_the_window_otherwise() {
    let read = |text: &str| context_window(&fixture_fields(text), backend_types::CC_CLAUDE);
    assert_eq!(read("effort: high\n"), Ok(None));
    assert_eq!(read("effort: high\ncontext_window: null\n"), Ok(None));
    assert_eq!(read("context_window: 128000\n"), Ok(Some(128_000)));
    assert_eq!(read("context_window: 100000\n"), Ok(Some(100_000)));
  }

  #[test]
  fn a_context_window_below_the_minimum_or_not_a_positive_integer_fails_the_option_model_by_name() {
    for value in ["99999", "0", "-1", "\"abc\"", "128000.5"] {
      let error = option_model(&fixture_fields(&format!("context_window: {value}\n"))).unwrap_err();
      assert_eq!(error, "cc-claude option context_window must be an integer of at least 100000", "value {value}");
    }
    option_model(&fixture_fields("context_window: 128000\n")).expect("a window at the minimum or above passes");
  }
}
