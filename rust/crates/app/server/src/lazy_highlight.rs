//! The switch between the two forms of the chat page's highlight.js load.
//!
//! The lazy form loads the library when a code block first needs it (`web/static/js/highlight-lazy.js`). The other
//! form loads it in the page's head, before any script runs. `USE_LAZY_HIGHLIGHT` turns the lazy form on: unset or `1`
//! serves it, and `0` or `false` (any case) serves the head form. The chat page template reads the flag.

/// The environment variable that chooses the form.
pub const USE_LAZY_HIGHLIGHT: &str = "USE_LAZY_HIGHLIGHT";

/// Whether the chat page loads highlight.js on its first code block, read from [`USE_LAZY_HIGHLIGHT`].
pub fn enabled_from_env() -> bool {
  enabled_from_value(std::env::var(USE_LAZY_HIGHLIGHT))
}

fn enabled_from_value(value: Result<String, std::env::VarError>) -> bool {
  match value {
    Ok(value) => {
      let value = value.trim();
      value != "0" && !value.eq_ignore_ascii_case("false")
    }
    Err(std::env::VarError::NotPresent | std::env::VarError::NotUnicode(_)) => true,
  }
}
