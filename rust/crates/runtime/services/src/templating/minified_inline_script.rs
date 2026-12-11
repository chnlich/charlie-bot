//! The minified form of a page's inline script, from the build-time table that the server passes to the engine.
//!
//! The table lives in `app/server` and its build script reads `web/`, so this crate never links it: `Templating::new`
//! takes the lookup as an argument. `USE_MINIFIED_INLINE_JS` turns the form on when a lookup is given. Unset or `1`
//! serves each compressed name's minified text, and a pass-through name's source with its comments removed. `0` or
//! `false` (any case) serves every name's source with its comments removed. A name the table lacks, or a source whose
//! sha256 differs from its row, fails the render and names the template.

use charliebot_core::text_repr::sha256_bytes_hex;
use minijinja::{Error, ErrorKind};

use crate::inlined_script;

/// The environment variable that turns the minified form on or off.
pub const USE_MINIFIED_INLINE_JS: &str = "USE_MINIFIED_INLINE_JS";

/// One name's row of the build-time table. `minified` is the minified text, or `None` for a pass-through name.
pub struct InlineJsRow {
  pub name: &'static str,
  pub sha256: &'static str,
  pub minified: Option<&'static str>,
}

/// The table lookup: the row of a loader-served name, or `None` when the table holds no row for it.
pub type InlineJsLookup = fn(&str) -> Option<&'static InlineJsRow>;

/// Whether the switch leaves the minified form on: unset means on, and `0` or `false` (any case) means off.
pub fn enabled_from_env() -> bool {
  enabled_from_value(std::env::var(USE_MINIFIED_INLINE_JS))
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

/// The text the loader serves for the `.js` template `name` when the form is on, given its source `source`.
pub fn served(lookup: InlineJsLookup, name: &str, source: &str) -> Result<String, Error> {
  let Some(row) = lookup(name) else {
    return Err(Error::new(
      ErrorKind::InvalidOperation,
      format!("{name} has no row in the minified inline script table; rebuild charliebot-server"),
    ));
  };
  // Each row's sha256 is the lowercase hex that build.rs writes, the form that sha256_bytes_hex returns.
  if sha256_bytes_hex(source.as_bytes()) != row.sha256 {
    return Err(Error::new(
      ErrorKind::InvalidOperation,
      format!("{name} changed after the minified inline script table was built; rebuild charliebot-server"),
    ));
  }
  Ok(match row.minified {
    Some(minified) => minified.to_string(),
    None => inlined_script::without_comments(source),
  })
}

#[cfg(test)]
mod tests {
  use std::env::VarError;

  use super::{InlineJsRow, enabled_from_value, served};
  use crate::inlined_script;

  /// The source `let x = 1;` and its sha256, and its minified text.
  static COMPRESSED: InlineJsRow = InlineJsRow {
    name: "js/tiny.js",
    sha256: "4c2e6a8978be608645aa7a4732a66dff996b24a6f5be1703b2fa8a2c1b198baa",
    minified: Some("let x=1;"),
  };
  /// The source `var pass = 2; // note` and its sha256. A pass-through row holds no minified text.
  static PASS_THROUGH: InlineJsRow = InlineJsRow {
    name: "js/pass.js",
    sha256: "ba0df860e7f677a49bd7b60341175e9c7e764aa1af2ba43355ed7ce93315c28b",
    minified: None,
  };

  fn lookup(name: &str) -> Option<&'static InlineJsRow> {
    match name {
      "js/tiny.js" => Some(&COMPRESSED),
      "js/pass.js" => Some(&PASS_THROUGH),
      _ => None,
    }
  }

  #[test]
  fn the_switch_is_on_unless_it_reads_zero_or_false() {
    assert!(enabled_from_value(Err(VarError::NotPresent)));
    assert!(enabled_from_value(Ok("1".to_string())));
    assert!(!enabled_from_value(Ok("0".to_string())));
    assert!(!enabled_from_value(Ok(" FALSE ".to_string())));
  }

  #[test]
  fn a_compressed_name_serves_its_table_text_and_a_pass_through_name_its_stripped_source() {
    assert_eq!(served(lookup, "js/tiny.js", "let x = 1;\n").unwrap(), "let x=1;");
    assert_eq!(
      served(lookup, "js/pass.js", "var pass = 2; // note\n").unwrap(),
      inlined_script::without_comments("var pass = 2; // note\n")
    );
  }

  #[test]
  fn a_name_without_a_row_or_with_a_changed_source_fails_and_names_the_template() {
    let missing = served(lookup, "js/no-such-template.js", "let x = 1;\n").unwrap_err();
    assert!(missing.to_string().contains("js/no-such-template.js"), "{missing}");

    let changed = served(lookup, "js/tiny.js", "const changed = 1;").unwrap_err();
    assert!(changed.to_string().contains("js/tiny.js"), "{changed}");
  }
}
