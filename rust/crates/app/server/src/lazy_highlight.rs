//! The switch between the two forms of the chat page's highlight.js load.
//!
//! The lazy form loads the library when a code block first needs it
//! (`web/static/js/highlight-lazy.js`). The other form loads it in the page's head, before any
//! script runs. `USE_LAZY_HIGHLIGHT` turns the lazy form on: unset, `1` and `true` serve it, and
//! `0` and `false` (any case) serve the head form. The value is read by the shared switch parser
//! in
//! `charliebot_core::env_switch`, so any other value is an error. `main` reads the switch once at startup, where
//! that error stops the server, and the app state carries the flag to the chat page template.

use charliebot_core::env_switch;

/// The environment variable that chooses the form.
pub const USE_LAZY_HIGHLIGHT: &str = "USE_LAZY_HIGHLIGHT";

/// Reads the switch from the environment. An unparseable value is an error that stops startup.
pub fn enabled_from_env() -> Result<bool, String> {
  env_switch::enabled_from_env(USE_LAZY_HIGHLIGHT)
}

#[cfg(test)]
mod tests {
  use std::env::VarError;
  use std::ffi::OsString;
  use std::os::unix::ffi::OsStringExt;

  use charliebot_core::env_switch::enabled_from_value;

  use super::USE_LAZY_HIGHLIGHT;

  #[test]
  fn unset_and_on_values_match_the_shared_parser() {
    assert_eq!(enabled_from_value(USE_LAZY_HIGHLIGHT, Err(VarError::NotPresent)), Ok(true));
    assert_eq!(enabled_from_value(USE_LAZY_HIGHLIGHT, Ok("1".to_string())), Ok(true));
    assert_eq!(enabled_from_value(USE_LAZY_HIGHLIGHT, Ok(" true ".to_string())), Ok(true));
  }

  #[test]
  fn zero_is_off_and_false_is_off() {
    assert_eq!(enabled_from_value(USE_LAZY_HIGHLIGHT, Ok("0".to_string())), Ok(false));
    assert_eq!(enabled_from_value(USE_LAZY_HIGHLIGHT, Ok("FALSE".to_string())), Ok(false));
  }

  #[test]
  fn off_and_no_are_rejected_by_the_shared_parser() {
    for value in ["off", "no"] {
      let result = enabled_from_value(USE_LAZY_HIGHLIGHT, Ok(value.to_string()));
      assert!(result.is_err(), "{value}: {result:?}");
    }
  }

  #[test]
  fn a_non_utf8_value_is_rejected_by_the_shared_parser() {
    let not_utf8 = VarError::NotUnicode(OsString::from_vec(vec![0xff]));
    let result = enabled_from_value(USE_LAZY_HIGHLIGHT, Err(not_utf8));
    assert!(matches!(result, Err(error) if error.starts_with("USE_LAZY_HIGHLIGHT is not UTF-8")));
  }

  #[test]
  fn the_startup_read_fails_on_a_bad_value_and_yields_one_flag_for_a_good_one() {
    // `main` reads the value once and stops on the error; the chat page reads the flag the state
    // carries.
    let error = enabled_from_value(USE_LAZY_HIGHLIGHT, Ok("maybe".to_string())).unwrap_err();
    assert!(error.starts_with(USE_LAZY_HIGHLIGHT), "{error}");
    assert_eq!(enabled_from_value(USE_LAZY_HIGHLIGHT, Ok("0".to_string())), Ok(false));
    assert_eq!(enabled_from_value(USE_LAZY_HIGHLIGHT, Err(VarError::NotPresent)), Ok(true));
  }
}
