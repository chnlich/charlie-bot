//! The readers of backend option fields that the backend types share. Each reader takes the backend type and the field
//! name, and it names both in its refusal, so every type keeps the wording of its own option errors.

use charliebot_core::config::EXTRA_BODY_KEY;
use serde_json::{Map, Value as JsonValue};
use serde_yaml::{Mapping, Value};

/// A boolean field, read with `default` when the entry omits it. Any other value, null included, is refused.
pub fn flag(fields: &Mapping, backend_type: &str, name: &str, default: bool) -> Result<bool, String> {
  match fields.get(name) {
    None => Ok(default),
    Some(Value::Bool(value)) => Ok(*value),
    Some(_) => Err(format!("{backend_type} option {name} must be a boolean")),
  }
}

/// A string field that the entry must set. A string is the value, and an absent or non-string field is refused.
pub fn required_text(fields: &Mapping, backend_type: &str, name: &str) -> Result<String, String> {
  match fields.get(name) {
    None => Err(format!("{backend_type} option {name} is required")),
    Some(Value::String(text)) => Ok(text.clone()),
    Some(_) => Err(format!("{backend_type} option {name} must be a string")),
  }
}

/// An integer field greater than 0, read as `None` when absent or null. Any other value is refused with
/// `expected` completing the message: `must be {expected}`.
pub fn optional_positive_integer(
  fields: &Mapping,
  backend_type: &str,
  name: &str,
  expected: &str,
) -> Result<Option<i64>, String> {
  match fields.get(name) {
    None | Some(Value::Null) => Ok(None),
    Some(value) => match value.as_i64() {
      Some(count) if count > 0 => Ok(Some(count)),
      _ => Err(format!("{backend_type} option {name} must be {expected}")),
    },
  }
}

/// The `extra_body` mapping of an entry, read as a JSON object. An absent field is empty, and a field that is not a
/// mapping is refused.
pub fn extra_body(fields: &Mapping, backend_type: &str) -> Result<Map<String, JsonValue>, String> {
  match fields.get(EXTRA_BODY_KEY) {
    None => Ok(Map::new()),
    Some(Value::Mapping(mapping)) => charliebot_core::config::yaml_mapping_to_json(mapping)
      .map_err(|error| format!("{backend_type} option {EXTRA_BODY_KEY}: {error}")),
    Some(_) => Err(format!("{backend_type} option {EXTRA_BODY_KEY} must be a mapping")),
  }
}

/// The mapping of `text`, a YAML option fixture.
#[cfg(test)]
pub fn fixture_fields(text: &str) -> Mapping {
  serde_yaml::from_str(text).expect("the fixture is YAML")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_flag_defaults_when_absent_and_refuses_anything_but_a_boolean() {
    assert_eq!(flag(&fixture_fields(""), "t", "f", true), Ok(true));
    assert_eq!(flag(&fixture_fields("f: false\n"), "t", "f", true), Ok(false));
    assert_eq!(flag(&fixture_fields("f: null\n"), "t", "f", true).unwrap_err(), "t option f must be a boolean");
  }

  #[test]
  fn a_required_text_names_its_type_and_field_when_refused() {
    assert_eq!(required_text(&fixture_fields("f: x\n"), "t", "f"), Ok("x".to_string()));
    assert_eq!(required_text(&fixture_fields(""), "t", "f").unwrap_err(), "t option f is required");
    assert_eq!(required_text(&fixture_fields("f: 3\n"), "t", "f").unwrap_err(), "t option f must be a string");
  }

  #[test]
  fn a_positive_integer_reads_null_as_absent_and_names_the_expected_form() {
    assert_eq!(optional_positive_integer(&fixture_fields("f: 2\n"), "t", "f", "x"), Ok(Some(2)));
    assert_eq!(optional_positive_integer(&fixture_fields("f: null\n"), "t", "f", "x"), Ok(None));
    assert_eq!(optional_positive_integer(&fixture_fields(""), "t", "f", "x"), Ok(None));
    assert_eq!(
      optional_positive_integer(&fixture_fields("f: 0\n"), "t", "f", "x").unwrap_err(),
      "t option f must be x"
    );
  }

  #[test]
  fn extra_body_is_an_empty_object_when_absent() {
    assert_eq!(extra_body(&fixture_fields(""), "t"), Ok(Map::new()));
    assert_eq!(
      extra_body(&fixture_fields("extra_body: 1\n"), "t").unwrap_err(),
      "t option extra_body must be a mapping"
    );
  }
}
