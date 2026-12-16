//! The switch between the two forms of the chat page's highlight.js load.
//!
//! The lazy form loads the library when a code block first needs it (`web/static/js/highlight-lazy.js`). The other
//! form loads it in the page's head, before any script runs. `USE_LAZY_HIGHLIGHT` turns the lazy form on: unset, `1`
//! and `true` serve it, and `0` and `false` (any case) serve the head form. The value is read by the shared switch
//! parser in `env_switch`, so any other value is an error. The chat page template reads the flag.

use std::env::VarError;

use crate::env_switch;

/// The environment variable that chooses the form.
pub const USE_LAZY_HIGHLIGHT: &str = "USE_LAZY_HIGHLIGHT";

/// Whether the chat page loads highlight.js on its first code block, read from [`USE_LAZY_HIGHLIGHT`].
///
/// Panics with the shared parser's message when the value is rejected, so the page request that reads it fails.
pub fn enabled_from_env() -> bool {
  enabled_from_value(std::env::var(USE_LAZY_HIGHLIGHT))
}

fn enabled_from_value(value: Result<String, VarError>) -> bool {
  let switch = env_switch::enabled_from_value(USE_LAZY_HIGHLIGHT, value);
  switch.unwrap_or_else(|error| panic!("{error}"))
}

#[cfg(test)]
mod tests {
  use std::env::VarError;
  use std::ffi::OsString;
  use std::os::unix::ffi::OsStringExt;

  use super::enabled_from_value;

  #[test]
  fn unset_and_on_values_serve_the_lazy_form() {
    assert!(enabled_from_value(Err(VarError::NotPresent)));
    assert!(enabled_from_value(Ok("1".to_string())));
    assert!(enabled_from_value(Ok(" true ".to_string())));
  }

  #[test]
  fn zero_and_false_serve_the_head_form() {
    assert!(!enabled_from_value(Ok("0".to_string())));
    assert!(!enabled_from_value(Ok("FALSE".to_string())));
  }

  #[test]
  #[should_panic(expected = "USE_LAZY_HIGHLIGHT must be")]
  fn off_is_rejected_by_the_shared_parser() {
    enabled_from_value(Ok("off".to_string()));
  }

  #[test]
  #[should_panic(expected = "USE_LAZY_HIGHLIGHT must be")]
  fn no_is_rejected_by_the_shared_parser() {
    enabled_from_value(Ok("no".to_string()));
  }

  #[test]
  #[should_panic(expected = "USE_LAZY_HIGHLIGHT is not UTF-8")]
  fn a_non_utf8_value_is_rejected_by_the_shared_parser() {
    enabled_from_value(Err(VarError::NotUnicode(OsString::from_vec(vec![0xff]))));
  }
}
