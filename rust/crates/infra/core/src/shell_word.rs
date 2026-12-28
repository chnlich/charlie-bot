//! One text as one POSIX shell word, for every command line CharlieBot writes for a shell.

/// `text` single-quoted, so the shell reads it literally. An embedded single quote is written `'\''`.
pub fn quoted(text: &str) -> String {
  format!("'{}'", text.replace('\'', "'\\''"))
}

/// `text` unchanged when every character is safe for the shell, else [`quoted`]. The empty text is quoted.
pub fn quoted_if_needed(text: &str) -> String {
  let safe =
    |character: char| character.is_ascii_alphanumeric() || "_@%+=:,./-".contains(character);
  if !text.is_empty() && text.chars().all(safe) { text.to_string() } else { quoted(text) }
}

#[cfg(test)]
mod tests {
  use std::process::Command;

  use super::{quoted, quoted_if_needed};

  #[test]
  fn a_quoted_word_keeps_every_character_literal() {
    assert_eq!(quoted("echo 'a b'"), r#"'echo '\''a b'\'''"#);
    assert_eq!(quoted("x\ny"), "'x\ny'");
    assert_eq!(quoted("$(rm -rf /) `id` ${HOME}"), "'$(rm -rf /) `id` ${HOME}'");
    assert_eq!(quoted(""), "''");
  }

  #[test]
  #[ignore = "integration"]
  fn a_shell_reads_a_quoted_word_back() {
    let word = "a'b;$(touch x)";
    let out = Command::new("sh")
      .arg("-c")
      .arg(format!("printf %s {}", quoted(word)))
      .output()
      .expect("sh runs");
    assert_eq!(String::from_utf8_lossy(&out.stdout), word);
  }

  #[test]
  fn only_a_word_with_an_unsafe_character_is_quoted_when_quoting_is_optional() {
    assert_eq!(quoted_if_needed("/tmp/run_1.2-x"), "/tmp/run_1.2-x");
    assert_eq!(quoted_if_needed("a=b:c@d%e+f,g"), "a=b:c@d%e+f,g");
    assert_eq!(quoted_if_needed(""), "''");
    assert_eq!(quoted_if_needed("it's"), r"'it'\''s'");
    assert_eq!(quoted_if_needed("echo hi"), "'echo hi'");
  }
}
