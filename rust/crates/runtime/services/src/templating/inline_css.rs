//! The inline copy of an application stylesheet. Keep the rules and whitespace in place so that removing an
//! editor's note cannot join tokens or turn a compound selector into a descendant selector.

/// Only a comment on its own lines between rules or declarations can leave the sheet. A string can cross a
/// newline with a backslash and an unquoted URL can start on the line after its opening parenthesis.
pub(super) fn served(css: &str) -> String {
  let mut out = String::with_capacity(css.len());
  let mut rest = css;
  while let Some((before, opened)) = rest.split_once("/*") {
    let Some((note, after)) = opened.split_once("*/") else { break };
    let previous = before.trim_ascii_end();
    let own_lines = (before.is_empty() || before.trim_end_matches([' ', '\t']).ends_with('\n'))
      && (previous.is_empty() || previous.ends_with([';', '{', '}']))
      && after.split('\n').next().unwrap().trim_ascii().is_empty();
    out.push_str(before);
    if !own_lines {
      out.push_str("/*");
      out.push_str(note);
      out.push_str("*/");
    }
    rest = after;
  }
  out.push_str(rest);
  out
}

#[cfg(test)]
mod tests {
  use super::served;

  #[test]
  fn only_standalone_notes_leave_the_inline_copy() {
    let rules = concat!(
      ".a/**/.b { content: '/* literal */'; }\n",
      ".c { content: 'one\\\n/* two */\\\nthree'; }\n",
      ".d { background: url(\n/*path*/\n); }\n",
      "/* no close"
    );
    let sheet = format!("/* first */\n.a {{\n  /* two\n     lines */\n  color: red;\n}}\n{rules}");
    assert_eq!(served(&sheet), format!("\n.a {{\n  \n  color: red;\n}}\n{rules}"));
  }
}
