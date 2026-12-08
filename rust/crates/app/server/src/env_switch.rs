//! The server's on/off environment switches. Unset, `1` and `true` turn a switch on, and `0` and `false` (any case)
//! turn it off. Any other value is an error that stops the server at startup.

use std::env::VarError;

/// Reads the switch `name` from the environment.
pub fn enabled_from_env(name: &str) -> Result<bool, String> {
  enabled_from_value(name, std::env::var(name))
}

/// Reads the switch `name` from the environment's answer for it.
pub fn enabled_from_value(name: &str, value: Result<String, VarError>) -> Result<bool, String> {
  let value = match value {
    Ok(value) => value,
    Err(VarError::NotPresent) => return Ok(true),
    Err(VarError::NotUnicode(raw)) => return Err(format!("{name} is not UTF-8: {raw:?}")),
  };
  let trimmed = value.trim();
  if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
    Ok(false)
  } else if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
    Ok(true)
  } else {
    Err(format!("{name} must be 0, false, 1 or true, got {value:?}"))
  }
}

#[cfg(test)]
mod tests {
  use std::env::VarError;

  use super::enabled_from_value;

  const SWITCH: &str = "ENABLE_SYNTHETIC_SWITCH";

  #[test]
  fn the_switch_is_on_unless_it_is_0_or_false_and_another_value_is_an_error() {
    assert_eq!(enabled_from_value(SWITCH, Err(VarError::NotPresent)), Ok(true));
    assert_eq!(enabled_from_value(SWITCH, Ok("1".to_string())), Ok(true));
    assert_eq!(enabled_from_value(SWITCH, Ok("0".to_string())), Ok(false));
    assert_eq!(enabled_from_value(SWITCH, Ok(" FALSE ".to_string())), Ok(false));
    assert!(enabled_from_value(SWITCH, Ok("no".to_string())).is_err());
  }

  #[test]
  fn an_error_names_the_switch_it_came_from() {
    let error = enabled_from_value(SWITCH, Ok("no".to_string())).unwrap_err();
    assert!(error.starts_with(SWITCH), "{error}");
  }
}
