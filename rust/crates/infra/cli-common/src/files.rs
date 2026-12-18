//! The required-file reads: a `--file` argument or stdin. File reads carry text-mode line endings.

use std::io::Read as _;
use std::path::Path;

use charliebot_core::str_methods::universal_newlines;

use crate::exit::CliExit;

/// The file's UTF-8 text with text-mode line endings, where `\r\n` and a lone `\r` read as `\n`.
pub fn read_text_mode(path: &Path) -> Result<String, CliExit> {
  let content = std::fs::read_to_string(path).map_err(|error| CliExit::error(error.to_string()))?;
  Ok(universal_newlines(&content))
}

/// A required text file, a usage error on a missing or empty one. The text carries text-mode line
/// endings (see [`read_text_mode`]).
pub fn read_required_text_file(flag_name: &str, file_path: &str) -> Result<String, CliExit> {
  read_required_text_path(flag_name, Path::new(file_path))
}

/// [`read_required_text_file`] on an already-resolved path.
pub fn read_required_text_path(flag_name: &str, path: &Path) -> Result<String, CliExit> {
  if !path.is_file() {
    return Err(CliExit::usage(format!("{flag_name} not found: {}", path.display())));
  }
  let content = read_text_mode(path)?;
  if content.trim().is_empty() {
    return Err(CliExit::usage(format!("{flag_name} is empty: {}", path.display())));
  }
  Ok(content)
}

/// The reply text: stdin when the arg is `-`, else the file's text.
pub fn read_reply_text(file_arg: &str) -> Result<String, CliExit> {
  read_reply_text_from(file_arg, &mut std::io::stdin().lock())
}

fn read_reply_text_from(file_arg: &str, stdin: &mut impl std::io::Read) -> Result<String, CliExit> {
  if file_arg == "-" {
    let mut text = String::new();
    stdin.read_to_string(&mut text).map_err(|error| CliExit::error(error.to_string()))?;
    if text.trim().is_empty() {
      return Err(CliExit::usage("--file - read no text from stdin"));
    }
    return Ok(text);
  }
  read_required_text_file("--file", file_arg)
}

/// A draft body read exactly as stored: the file's bytes with no line-ending rewrite, `-` for stdin. A missing or
/// empty body is a usage error.
pub fn read_exact_text(file_arg: &str) -> Result<String, CliExit> {
  let text = if file_arg == "-" {
    let mut text = String::new();
    std::io::stdin()
      .read_to_string(&mut text)
      .map_err(|error| CliExit::error(error.to_string()))?;
    text
  } else {
    let path = Path::new(file_arg);
    if !path.is_file() {
      return Err(CliExit::usage(format!("--file not found: {file_arg}")));
    }
    std::fs::read_to_string(path).map_err(|error| CliExit::error(error.to_string()))?
  };
  if text.trim().is_empty() {
    return Err(CliExit::usage(format!("--file is empty: {file_arg}")));
  }
  Ok(text)
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Cursor;

  #[test]
  fn a_text_file_reads_with_text_mode_line_endings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("message.txt");
    std::fs::write(&path, "first\r\nsecond\rthird\n").unwrap();

    let text = read_required_text_file("--file", path.to_str().unwrap()).unwrap();

    assert_eq!(text, "first\nsecond\nthird\n");
  }

  #[test]
  fn a_draft_body_keeps_its_line_endings_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("body.txt");
    std::fs::write(&path, "first\r\nsecond\rthird\n").unwrap();

    let text = read_exact_text(path.to_str().unwrap()).unwrap();

    assert_eq!(text, "first\r\nsecond\rthird\n");
  }

  #[test]
  fn a_missing_or_empty_draft_body_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.txt");
    std::fs::write(&empty, "  \n").unwrap();

    assert_eq!(read_exact_text("/no/such/file").unwrap_err().code, 2);
    assert_eq!(read_exact_text(empty.to_str().unwrap()).unwrap_err().code, 2);
  }

  #[test]
  fn a_reply_file_of_dash_reads_stdin() {
    let mut stdin = Cursor::new("reply from stdin\n");

    assert_eq!(read_reply_text_from("-", &mut stdin).unwrap(), "reply from stdin\n");
  }
}
