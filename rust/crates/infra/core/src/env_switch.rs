//! The on/off environment switches. Unset, `1` and `true` turn a switch on, and `0` and `false` (any case) turn it off.
//! The two readings differ on any other value: [`enabled_from_env`] returns an error, and [`on_unless_off`] leaves the
//! switch on.

use std::env::VarError;
use std::ffi::OsStr;

/// Reads the switch `name`, which stays on when unset, not UTF-8, or any text but `0` and `false` (any case).
pub fn on_unless_off(name: &str) -> bool {
  value_on_unless_off(std::env::var_os(name).as_deref())
}

fn value_on_unless_off(value: Option<&OsStr>) -> bool {
  value.and_then(OsStr::to_str).is_none_or(|value| !spells_off(value.trim()))
}

fn spells_off(trimmed: &str) -> bool {
  trimmed == "0" || trimmed.eq_ignore_ascii_case("false")
}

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
  if spells_off(trimmed) {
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
  use std::ffi::OsStr;
  use std::os::unix::ffi::OsStrExt;

  use super::{enabled_from_value, value_on_unless_off};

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
  fn the_lenient_reading_turns_off_only_on_0_or_false() {
    assert!(value_on_unless_off(None));
    assert!(value_on_unless_off(Some(OsStr::new("1"))));
    assert!(value_on_unless_off(Some(OsStr::new("no"))));
    assert!(
      value_on_unless_off(Some(OsStr::from_bytes(&[0xff]))),
      "a value that is not UTF-8 leaves the switch on"
    );
    assert!(!value_on_unless_off(Some(OsStr::new("0"))));
    assert!(!value_on_unless_off(Some(OsStr::new(" False "))));
  }

  #[test]
  fn an_error_names_the_switch_it_came_from() {
    let error = enabled_from_value(SWITCH, Ok("no".to_string())).unwrap_err();
    assert!(error.starts_with(SWITCH), "{error}");
  }
}
