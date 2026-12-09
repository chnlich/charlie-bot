//! The cc-openai-compatible option fields: `api_base`, `credential` and the review image-read switch.

use charliebot_core::backend_types;
use charliebot_core::config::{API_BASE_KEY, CREDENTIAL_KEY, OptionField, OptionFieldDefault};
use charliebot_registry::option_model::{self, UnknownOptionFieldStyle};
use serde_yaml::{Mapping, Value};

use crate::drivers::claude_code::options::{self, ENABLE_REVIEW_IMAGE_READS_DEFAULT, ENABLE_REVIEW_IMAGE_READS_KEY};

/// The `cc-openai-compatible` option's type-specific fields, in the order this crate declares them, each with the
/// value it holds when an entry omits it. `charliebot config get backends` renders them.
pub const SCHEMA: &[OptionField] = &[
  OptionField::field(API_BASE_KEY, OptionFieldDefault::Required),
  OptionField::field(CREDENTIAL_KEY, OptionFieldDefault::Null),
  OptionField::field(ENABLE_REVIEW_IMAGE_READS_KEY, OptionFieldDefault::Bool(ENABLE_REVIEW_IMAGE_READS_DEFAULT)),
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
    let api_base = match fields.get(API_BASE_KEY) {
      None => return Err(format!("{} option api_base is required", backend_types::CC_OPENAI_COMPATIBLE)),
      Some(Value::String(api_base)) => api_base.clone(),
      Some(_) => return Err(format!("{} option api_base must be a string", backend_types::CC_OPENAI_COMPATIBLE)),
    };
    let credential = match fields.get(CREDENTIAL_KEY) {
      None | Some(Value::Null) => None,
      Some(Value::String(credential)) => Some(credential.clone()),
      Some(_) => {
        return Err(format!("{} option credential must be a string or null", backend_types::CC_OPENAI_COMPATIBLE));
      }
    };
    let enable_review_image_reads = options::enable_review_image_reads(fields, backend_types::CC_OPENAI_COMPATIBLE)?;
    Ok(Self { api_base, credential, enable_review_image_reads })
  }
}

/// The option model the registry runs over each `cc-openai-compatible` entry at config load.
pub fn option_model(fields: &Mapping) -> Result<(), String> {
  CcOpenAiOption::from_fields(fields).map(|_| ())
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fields(text: &str) -> Mapping {
    serde_yaml::from_str(text).unwrap()
  }

  #[test]
  fn api_base_is_required_and_credential_is_optional() {
    let option = CcOpenAiOption::from_fields(&fields("api_base: https://upstream.example/v1\n")).unwrap();
    assert_eq!(
      option,
      CcOpenAiOption {
        api_base: "https://upstream.example/v1".to_string(),
        credential: None,
        enable_review_image_reads: true,
      }
    );
    let option = CcOpenAiOption::from_fields(&fields("api_base: x\ncredential: upstream\n")).unwrap();
    assert_eq!(option.credential.as_deref(), Some("upstream"));
    let option = CcOpenAiOption::from_fields(&fields("api_base: x\nenable_review_image_reads: false\n")).unwrap();
    assert!(!option.enable_review_image_reads);
    assert_eq!(
      CcOpenAiOption::from_fields(&fields("credential: upstream\n")).unwrap_err(),
      "cc-openai-compatible option api_base is required"
    );
    assert_eq!(
      CcOpenAiOption::from_fields(&fields("api_base: x\nextra: 1\n")).unwrap_err(),
      "unknown cc-openai-compatible option field \"extra\""
    );
  }
}
