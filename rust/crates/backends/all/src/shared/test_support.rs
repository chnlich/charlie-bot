//! The backend option builder that the drivers' unit tests share. A test sets the type fields it needs on the option.

use charliebot_core::config::{BackendOption, PoolBilling};
use charliebot_core::utc_datetime::UtcDateTime;
use serde_yaml::Mapping;

/// The UTC time of `text`, an RFC 3339 timestamp in a fixture.
pub fn at(text: &str) -> UtcDateTime {
  UtcDateTime::parse(text).unwrap()
}

/// A visible backend option named `id` of `backend_type`, running `model` under `billing`, with no type fields.
pub fn backend_option(
  id: &str,
  backend_type: &str,
  model: &str,
  billing: Option<PoolBilling>,
) -> BackendOption {
  BackendOption {
    id: id.to_string(),
    label: id.to_string(),
    model: model.to_string(),
    prompt_overlay: None,
    billing,
    backend_type: backend_type.to_string(),
    type_fields: Mapping::new(),
    visible: true,
    manager_turns_only: false,
  }
}
