//! The cc-openai-compatible option fields: `api_base`, `credential` and the review image-read switch.

use charliebot_core::backend_types;
use charliebot_core::config::{API_BASE_KEY, CREDENTIAL_KEY, OptionField, OptionFieldDefault};
use charliebot_services::option_model::{self, UnknownOptionFieldStyle, optional_text};
use serde_yaml::Mapping;

use crate::drivers::claude_code::options::{
  self, ENABLE_REVIEW_IMAGE_READS_DEFAULT, ENABLE_REVIEW_IMAGE_READS_KEY,
};
use crate::shared::options::{SIDE_QUESTION_MINUTES_KEY, required_text, side_question_limit};

/// The `cc-openai-compatible` option's type-specific fields, in the order this crate declares them, each with the
/// value it holds when an entry omits it. `charliebot config get backends` renders them.
pub const SCHEMA: &[OptionField] = &[
  OptionField::field(API_BASE_KEY, OptionFieldDefault::Required),
  OptionField::field(CREDENTIAL_KEY, OptionFieldDefault::Null),
  OptionField::field(
    ENABLE_REVIEW_IMAGE_READS_KEY,
    OptionFieldDefault::Bool(ENABLE_REVIEW_IMAGE_READS_DEFAULT),
  ),
  OptionField::field(SIDE_QUESTION_MINUTES_KEY, OptionFieldDefault::Null),
];

/// The type-specific fields of one `cc-openai-compatible` backend option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcOpenAiOption {
  /// The upstream OpenAI-compatible base URL.
  pub api_base: String,
  /// The `credentials.yaml` section whose `api_key` is the upstream bearer, when the option names one.
  pub credential: Option<String>,
  /// Whether the review runs of this upstream may read image and PDF files. The upstream sets it false when it rejects
  /// image or document content blocks.
  pub enable_review_image_reads: bool,
}

impl CcOpenAiOption {
  pub fn from_fields(fields: &Mapping) -> Result<Self, String> {
    option_model::validate_field_names(
      fields,
      SCHEMA,
      backend_types::CC_OPENAI_COMPATIBLE,
      UnknownOptionFieldStyle::Unknown,
    )?;
    let api_base = required_text(fields, backend_types::CC_OPENAI_COMPATIBLE, API_BASE_KEY)?;
    let credential = optional_text(fields, backend_types::CC_OPENAI_COMPATIBLE, CREDENTIAL_KEY)?;
    let enable_review_image_reads =
      options::enable_review_image_reads(fields, backend_types::CC_OPENAI_COMPATIBLE)?;
    side_question_limit(fields, backend_types::CC_OPENAI_COMPATIBLE)?;
    Ok(Self { api_base, credential, enable_review_image_reads })
  }
}

/// The option model the registry runs over each `cc-openai-compatible` entry at config load.
#[cfg(test)]
mod tests {
  use super::*;
  use crate::shared::options::fixture_fields;

  #[test]
  fn the_side_question_limit_is_refused_below_one_minute() {
    for value in ["0", "-5"] {
      let fields = fixture_fields(&format!("api_base: x\nside_question_minutes: {value}\n"));
      assert_eq!(
        CcOpenAiOption::from_fields(&fields).unwrap_err(),
        "cc-openai-compatible option side_question_minutes must be an integer of at least 1"
      );
    }
  }

  #[test]
  fn api_base_is_required_and_credential_is_optional() {
    let option =
      CcOpenAiOption::from_fields(&fixture_fields("api_base: https://upstream.example/v1\n"))
        .unwrap();
    assert_eq!(
      option,
      CcOpenAiOption {
        api_base: "https://upstream.example/v1".to_string(),
        credential: None,
        enable_review_image_reads: true,
      }
    );
    let option =
      CcOpenAiOption::from_fields(&fixture_fields("api_base: x\ncredential: upstream\n")).unwrap();
    assert_eq!(option.credential.as_deref(), Some("upstream"));
    let option = CcOpenAiOption::from_fields(&fixture_fields(
      "api_base: x\nenable_review_image_reads: false\n",
    ))
    .unwrap();
    assert!(!option.enable_review_image_reads);
    assert_eq!(
      CcOpenAiOption::from_fields(&fixture_fields("credential: upstream\n")).unwrap_err(),
      "cc-openai-compatible option api_base is required"
    );
    assert_eq!(
      CcOpenAiOption::from_fields(&fixture_fields("api_base: x\nextra: 1\n")).unwrap_err(),
      "unknown cc-openai-compatible option field \"extra\""
    );
  }
}
