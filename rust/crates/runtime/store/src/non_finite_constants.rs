//! The non-finite constants Python's `json` writes and JSON refuses. A document that holds one is refused, not read as
//! text that is not JSON.

use charliebot_core::text_repr::{INFINITY, NAN};

/// The first `NaN` or `Infinity` (`-Infinity` included) that stands as a bare word outside a JSON string.
pub(crate) fn non_finite_constant(text: &str) -> Option<&'static str> {
  let mut outside = String::with_capacity(text.len());
  let mut in_string = false;
  let mut escaped = false;
  for c in text.chars() {
    if !in_string {
      if c == '"' {
        in_string = true;
        outside.push(' ');
      } else {
        outside.push(c);
      }
    } else if escaped {
      escaped = false;
    } else if c == '\\' {
      escaped = true;
    } else if c == '"' {
      in_string = false;
    }
  }
  outside.split(|c: char| !c.is_ascii_alphanumeric()).find_map(|word| match word {
    NAN => Some(NAN),
    INFINITY => Some(INFINITY),
    _ => None,
  })
}

#[cfg(test)]
mod tests {
  use super::non_finite_constant;

  #[test]
  fn finds_a_bare_constant_and_skips_string_contents() {
    assert_eq!(non_finite_constant("NaN"), Some("NaN"));
    assert_eq!(non_finite_constant(r#"{"a": -Infinity}"#), Some("Infinity"));
    assert_eq!(non_finite_constant(r#"[1, NaN]"#), Some("NaN"));
    assert_eq!(non_finite_constant(r#"{"a": "NaN \" Infinity"}"#), None);
    assert_eq!(non_finite_constant("{not json"), None);
    assert_eq!(non_finite_constant("NaNx"), None);
  }
}
