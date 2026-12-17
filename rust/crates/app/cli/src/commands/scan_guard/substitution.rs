//! The command substitutions that a double-quoted string holds. A `$(...)` or a backtick pair inside double quotes is
//! shell that runs a command, so the scan-guard rules read the command it runs. This module reads no other scan-guard
//! module, so `search_paths` can use it without a module cycle.

/// The byte spans of the command text in each outermost substitution that a double-quoted string holds: the text
/// between `$(` and its matching `)`, or between a pair of backticks. An unclosed substitution runs to the end of the
/// text, so a search in it is still read.
pub(super) fn quoted_substitutions(shell: &str) -> Vec<(usize, usize)> {
  let bytes = shell.as_bytes();
  let mut spans = Vec::new();
  let mut in_double = false;
  let mut index = 0;
  while index < bytes.len() {
    index = match bytes[index] {
      b'\\' => index + 2,
      b'\'' if !in_double => find_from(bytes, index + 1, b'\'') + 1,
      b'"' => {
        in_double = !in_double;
        index + 1
      }
      b'$' if in_double && bytes.get(index + 1) == Some(&b'(') => {
        let end = substitution_close(bytes, index + 2);
        spans.push((index + 2, end));
        end + 1
      }
      b'`' if in_double => {
        let end = find_from(bytes, index + 1, b'`');
        spans.push((index + 1, end));
        end + 1
      }
      _ => index + 1,
    };
  }
  spans
}

/// The index of the first `delimiter` at or after `from`, or the text's length when none comes.
fn find_from(bytes: &[u8], from: usize, delimiter: u8) -> usize {
  bytes[from..].iter().position(|&byte| byte == delimiter).map_or(bytes.len(), |at| from + at)
}

/// The index of the `)` that closes a substitution whose text starts at `from`, or the text's length when none does.
/// Parentheses nest, and a quoted string or a backtick pair inside the text is read as its own text.
fn substitution_close(bytes: &[u8], from: usize) -> usize {
  let mut depth = 0usize;
  let mut index = from;
  while index < bytes.len() {
    index = match bytes[index] {
      b'\\' => index + 2,
      b'\'' => find_from(bytes, index + 1, b'\'') + 1,
      b'"' => quoted_close(bytes, index + 1) + 1,
      b'`' => find_from(bytes, index + 1, b'`') + 1,
      b'(' => {
        depth += 1;
        index + 1
      }
      b')' if depth == 0 => return index,
      b')' => {
        depth -= 1;
        index + 1
      }
      _ => index + 1,
    };
  }
  bytes.len()
}

/// The index of the `"` that closes a double-quoted string whose text starts at `from`, or the text's length when none
/// does. A `$(` inside the string opens a substitution, which `substitution_close` reads to its `)`.
fn quoted_close(bytes: &[u8], from: usize) -> usize {
  let mut index = from;
  while index < bytes.len() {
    index = match bytes[index] {
      b'\\' => index + 2,
      b'"' => return index,
      b'$' if bytes.get(index + 1) == Some(&b'(') => substitution_close(bytes, index + 2) + 1,
      _ => index + 1,
    };
  }
  bytes.len()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn texts(shell: &str) -> Vec<&str> {
    quoted_substitutions(shell).into_iter().map(|(start, end)| &shell[start..end]).collect()
  }

  #[test]
  fn a_substitution_in_double_quotes_is_its_command_text() {
    assert_eq!(texts(r#"echo "n: $(grep -rl foo | wc -l)""#), vec!["grep -rl foo | wc -l"]);
    assert_eq!(texts("echo \"`grep -rl foo`\""), vec!["grep -rl foo"]);
    assert_eq!(texts(r#"x="$(grep -rl "foo")""#), vec![r#"grep -rl "foo""#]);
    assert_eq!(texts(r#"echo "$(echo "$(ls)")""#), vec![r#"echo "$(ls)""#]);
    assert_eq!(texts(r#"echo "$(echo ')')""#), vec!["echo ')'"]);
  }

  #[test]
  fn a_substitution_outside_double_quotes_or_in_single_quotes_is_not_listed() {
    assert!(texts("echo $(grep -rl foo)").is_empty());
    assert!(texts("echo '$(grep -rl foo)'").is_empty());
    assert!(texts(r#"echo "\$(grep -rl foo)""#).is_empty());
  }

  #[test]
  fn an_unclosed_substitution_runs_to_the_end_of_the_text() {
    assert_eq!(texts(r#"echo "$(grep -rl foo"#), vec!["grep -rl foo"]);
  }
}
