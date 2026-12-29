//! Text reads of prompt sources: the decoding, its error, and the reuse of decoded sources across launches. A cached
//! read opens the file to check access and to bind the metadata and the bytes to the same file across a concurrent
//! rename.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use charliebot_core::str_methods::universal_newlines;
use charliebot_core::text_repr::str_repr;

const MAX_FILES: usize = 64;
const MAX_BYTES: usize = 256 * 1024;

struct Source {
  stamp: (u64, u64, u64, i64, i64, i64, i64),
  text: String,
}

static SOURCES: LazyLock<Mutex<HashMap<PathBuf, Source>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn read_source(path: &Path) -> Result<String, TextReadError> {
  let mut file = File::open(path).map_err(TextReadError::Io)?;
  let meta = file.metadata().map_err(TextReadError::Io)?;
  let stamp = (
    meta.dev(),
    meta.ino(),
    meta.len(),
    meta.mtime(),
    meta.mtime_nsec(),
    meta.ctime(),
    meta.ctime_nsec(),
  );
  if let Some(source) = SOURCES.lock().expect("prompt cache lock").get(path)
    && source.stamp == stamp
  {
    return Ok(source.text.clone());
  }
  let mut bytes = Vec::new();
  file.read_to_end(&mut bytes).map_err(TextReadError::Io)?;
  let text = decode_text(bytes)?;
  if meta.is_file() && text.len() <= MAX_BYTES {
    let mut sources = SOURCES.lock().expect("prompt cache lock");
    if sources.len() == MAX_FILES {
      sources.clear();
    }
    sources.insert(path.to_owned(), Source { stamp, text: text.clone() });
  }
  Ok(text)
}

/// A failed template or source read. A read raises either an `OSError` or a `UnicodeDecodeError`; the class name and
/// the text this type reports match that error.
#[derive(Debug)]
pub enum TextReadError {
  Io(io::Error),
  Decode(String),
}

impl TextReadError {
  /// The name of the exception class this failure raises.
  pub fn class_name(&self) -> &'static str {
    match self {
      Self::Io(error) => match error.kind() {
        ErrorKind::NotFound => "FileNotFoundError",
        ErrorKind::PermissionDenied => "PermissionError",
        ErrorKind::IsADirectory => "IsADirectoryError",
        ErrorKind::NotADirectory => "NotADirectoryError",
        _ => "OSError",
      },
      Self::Decode(_) => "UnicodeDecodeError",
    }
  }

  /// The text of the exception for a read of `path`.
  pub fn error_text(&self, path: &Path) -> String {
    match self {
      Self::Io(error) => {
        charliebot_core::os_error::errno_text(error, &str_repr(&path.display().to_string()))
          .unwrap_or_else(|| error.to_string())
      }
      Self::Decode(message) => message.clone(),
    }
  }

  /// The error a feature reports for a failed read of `path`: an OS error keeps its own text, and a file that is not
  /// UTF-8 names its path.
  pub fn into_error(self, path: &Path) -> anyhow::Error {
    match self {
      Self::Io(error) => anyhow::Error::new(error),
      Self::Decode(_) => anyhow::anyhow!("{} is not UTF-8", path.display()),
    }
  }
}

/// Reads a UTF-8 text file the way `Path.read_text(encoding="utf-8")` does: universal newlines turn `\r\n` and a lone
/// `\r` into `\n`.
pub fn read_text(path: &Path) -> Result<String, TextReadError> {
  decode_text(fs::read(path).map_err(TextReadError::Io)?)
}

fn decode_text(bytes: Vec<u8>) -> Result<String, TextReadError> {
  let text = String::from_utf8(bytes)
    .map_err(|error| TextReadError::Decode(error.utf8_error().to_string()))?;
  Ok(universal_newlines(&text))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_replacement_of_the_same_size_and_a_deletion_take_effect_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules");
    let next = dir.path().join("next");
    fs::write(&path, "one").unwrap();
    assert_eq!(read_source(&path).unwrap(), "one");
    assert_eq!(read_source(&path).unwrap(), "one");
    fs::write(&next, "two").unwrap();
    fs::rename(next, &path).unwrap();
    assert_eq!(read_source(&path).unwrap(), "two");
    fs::remove_file(&path).unwrap();
    assert!(read_source(&path).is_err());
  }
}
