//! The endpoint, declared context window, optional credential, optional effort, review image-read switch, request
//! headers and fixed request body fields of a `cc-anthropic-compatible` entry.

use charliebot_core::backend_types;
use charliebot_core::config::{
  API_BASE_KEY, CONTEXT_WINDOW_KEY, CREDENTIAL_KEY, EXTRA_BODY_KEY, OptionField, OptionFieldDefault,
};
use charliebot_services::option_model::{self, UnknownOptionFieldStyle, optional_text};
use serde_json::{Map, Value as JsonValue};
use serde_yaml::{Mapping, Value};

use crate::drivers::claude_code::options::{
  self, EFFORT_KEY, ENABLE_REVIEW_IMAGE_READS_DEFAULT, ENABLE_REVIEW_IMAGE_READS_KEY,
};
use crate::shared::options::{self as shared_options, SIDE_QUESTION_MINUTES_KEY, required_text};

/// The backend type name these option fields and their errors are keyed by.
pub const TYPE_NAME: &str = backend_types::CC_ANTHROPIC_COMPATIBLE;

const HEADERS: &str = "headers";

/// The `cc-anthropic-compatible` option's type-specific fields in [`CcAnthropicCompatibleOption`]'s declaration
/// order, each with the value the option holds when an entry omits it. `charliebot config get backends` renders
/// them, and [`CcAnthropicCompatibleOption::from_fields`] accepts each of these names and no other.
pub const SCHEMA: &[OptionField] = &[
  OptionField::field(API_BASE_KEY, OptionFieldDefault::Required),
  OptionField::field(CONTEXT_WINDOW_KEY, OptionFieldDefault::Required),
  OptionField::field(CREDENTIAL_KEY, OptionFieldDefault::Null),
  OptionField::field(EFFORT_KEY, OptionFieldDefault::Null),
  OptionField::field(
    ENABLE_REVIEW_IMAGE_READS_KEY,
    OptionFieldDefault::Bool(ENABLE_REVIEW_IMAGE_READS_DEFAULT),
  ),
  OptionField::field(HEADERS, OptionFieldDefault::EmptyMap),
  OptionField::field(EXTRA_BODY_KEY, OptionFieldDefault::EmptyMap),
  OptionField::field(SIDE_QUESTION_MINUTES_KEY, OptionFieldDefault::Null),
];

/// The type-specific fields of one Anthropic-compatible backend option.
#[derive(Debug, Clone, PartialEq)]
pub struct CcAnthropicCompatibleOption {
  /// The endpoint root Claude Code uses before appending its messages route.
  pub api_base: String,
  /// The declared model context window in tokens.
  pub context_window: u64,
  /// The credentials section whose `api_key` authenticates the endpoint, when present.
  pub credential: Option<String>,
  /// The Claude Code `--effort` level, passed on only when set.
  pub effort: Option<String>,
  /// Whether the review runs of this endpoint may read image and PDF files. The endpoint sets it false when it rejects
  /// image or document content blocks.
  pub enable_review_image_reads: bool,
  /// The request headers the launch routes to the endpoint, in the entry's order.
  pub headers: Vec<(String, String)>,
  /// The JSON object Claude Code merges into the body of every request to the endpoint.
  pub extra_body: Map<String, JsonValue>,
}

impl CcAnthropicCompatibleOption {
  pub fn from_fields(fields: &Mapping) -> Result<Self, String> {
    option_model::validate_field_names(
      fields,
      SCHEMA,
      TYPE_NAME,
      UnknownOptionFieldStyle::Unknown,
    )?;
    let api_base = required_text(fields, TYPE_NAME, API_BASE_KEY)?;
    if api_base.is_empty() {
      return Err(format!("{TYPE_NAME} option api_base must not be empty"));
    }
    if api_base.trim_end_matches('/').ends_with("/v1") {
      return Err(format!("{TYPE_NAME} api_base must be the endpoint root without /v1"));
    }
    let context_window = options::context_window(fields, TYPE_NAME)?
      .ok_or_else(|| format!("{TYPE_NAME} option context_window is required"))?;
    let credential = optional_text(fields, TYPE_NAME, CREDENTIAL_KEY)?;
    let effort = optional_text(fields, TYPE_NAME, EFFORT_KEY)?;
    let enable_review_image_reads = options::enable_review_image_reads(fields, TYPE_NAME)?;
    let headers = match fields.get(HEADERS) {
      None => Vec::new(),
      Some(Value::Mapping(headers)) => {
        let mut parsed = Vec::new();
        for (name, value) in headers {
          let Some(name) = name.as_str() else {
            return Err(format!("{TYPE_NAME} option headers keys must be strings"));
          };
          let Some(value) = value.as_str() else {
            return Err(format!("{TYPE_NAME} option headers values must be strings"));
          };
          parsed.push((name.to_string(), value.to_string()));
        }
        parsed
      }
      Some(_) => return Err(format!("{TYPE_NAME} option headers must be a mapping of strings")),
    };
    let extra_body = shared_options::extra_body(fields, TYPE_NAME)?;
    shared_options::side_question_limit(fields, TYPE_NAME)?;
    Ok(Self {
      api_base,
      context_window,
      credential,
      effort,
      enable_review_image_reads,
      headers,
      extra_body,
    })
  }
}

/// The option model that validates the fields of a `cc-anthropic-compatible` config entry.
#[cfg(test)]
mod tests {
  use super::*;
  use crate::shared::options::fixture_fields;

  #[test]
  fn the_side_question_limit_is_refused_below_one_minute() {
    for value in ["0", "-5"] {
      let fields = fixture_fields(&format!(
        "api_base: https://upstream.example\ncontext_window: 200000\nside_question_minutes: {value}\n"
      ));
      assert_eq!(
        CcAnthropicCompatibleOption::from_fields(&fields).unwrap_err(),
        "cc-anthropic-compatible option side_question_minutes must be an integer of at least 1"
      );
    }
  }

  #[test]
  fn a_launcher_or_host_key_fails_the_option_model_by_name() {
    let base = "api_base: https://upstream.example\ncontext_window: 200000\n";
    for key in ["cli_binary", "host_auth_alias"] {
      let error =
        CcAnthropicCompatibleOption::from_fields(&fixture_fields(&format!("{base}{key}: x\n")))
          .unwrap_err();
      assert!(error.contains(key), "{error}");
    }
  }

  /// The gateway's window takes the subscription option's contract: a required positive integer of at least the minimum.
  #[test]
  fn the_gateway_window_is_required_and_refused_below_the_minimum_by_name() {
    let base = "api_base: https://upstream.example\n";
    let missing = CcAnthropicCompatibleOption::from_fields(&fixture_fields(base)).unwrap_err();
    assert_eq!(missing, "cc-anthropic-compatible option context_window is required");
    let below = CcAnthropicCompatibleOption::from_fields(&fixture_fields(&format!(
      "{base}context_window: 99999\n"
    )));
    assert_eq!(
      below.unwrap_err(),
      "cc-anthropic-compatible option context_window must be an integer of at least 100000"
    );
  }
}
