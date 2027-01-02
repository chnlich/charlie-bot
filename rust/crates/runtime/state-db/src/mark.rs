//! The copy mark: one text value that records how far a database row and the file it copies agree.
//!
//! A mark holds a file's size and modification time in nanoseconds since the Unix epoch, and whether the copy of the
//! row into the file is still due. While a copy is due the mark keeps the last agreed size and time, so a file an
//! older version changed after the row was written still differs from the mark and is noticed.
//!
//! The stored form is `<size>:<mtime_ns>` when the copy is done and `due:<size>:<mtime_ns>` while it is due. The
//! crate parses and formats it; it holds no rule about when a file is copied.

use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};

use crate::error::{Error, Result};

/// One file's copy state as a row's `*_sig` column stores it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileMark {
  /// The file's size in bytes at the last agreed state.
  pub size: u64,
  /// The file's modification time in nanoseconds since the Unix epoch.
  pub mtime_ns: i64,
  /// Whether copying the row into the file is still due. While due, `size` and `mtime_ns` keep the last agreed
  /// values, not the file's current ones.
  pub copy_due: bool,
}

impl FileMark {
  /// A mark with every field given.
  pub fn new(size: u64, mtime_ns: i64, copy_due: bool) -> Self {
    Self { size, mtime_ns, copy_due }
  }

  /// A mark whose copy is done: the file matches the row.
  pub fn agreed(size: u64, mtime_ns: i64) -> Self {
    Self { size, mtime_ns, copy_due: false }
  }

  /// A mark whose copy is still due, keeping the last agreed `size` and `mtime_ns`.
  pub fn due(size: u64, mtime_ns: i64) -> Self {
    Self { size, mtime_ns, copy_due: true }
  }

  /// The mark of the file at `path`, agreed: its size and modification time. `Ok(None)` when the file does not
  /// exist; any other failure is an [`Error::Io`].
  pub fn of(path: &Path) -> Result<Option<Self>> {
    let metadata = match fs::metadata(path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(error.into()),
    };
    Ok(Some(Self::from_metadata(&metadata)?))
  }

  /// The agreed mark of a file with `metadata`.
  pub fn from_metadata(metadata: &fs::Metadata) -> Result<Self> {
    Ok(Self::agreed(metadata.len(), mtime_ns(metadata.modified()?)))
  }
}

/// The modification time of `time` in nanoseconds since the Unix epoch, negative before it.
fn mtime_ns(time: SystemTime) -> i64 {
  match time.duration_since(UNIX_EPOCH) {
    Ok(duration) => duration.as_nanos().min(i64::MAX as u128) as i64,
    Err(error) => -(error.duration().as_nanos().min(i64::MAX as u128) as i64),
  }
}

impl Display for FileMark {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    if self.copy_due {
      write!(f, "due:{}:{}", self.size, self.mtime_ns)
    } else {
      write!(f, "{}:{}", self.size, self.mtime_ns)
    }
  }
}

impl FromStr for FileMark {
  type Err = Error;

  fn from_str(text: &str) -> Result<Self> {
    let (copy_due, rest) = match text.strip_prefix("due:") {
      Some(rest) => (true, rest),
      None => (false, text),
    };
    let (size, mtime) = rest
      .split_once(':')
      .ok_or_else(|| Error::failure(format!("malformed copy mark {text:?}")))?;
    if mtime.contains(':') {
      return Err(Error::failure(format!("malformed copy mark {text:?}")));
    }
    let size =
      size.parse::<u64>().map_err(|_| Error::failure(format!("malformed copy mark {text:?}")))?;
    let mtime_ns =
      mtime.parse::<i64>().map_err(|_| Error::failure(format!("malformed copy mark {text:?}")))?;
    Ok(Self { size, mtime_ns, copy_due })
  }
}

impl FromSql for FileMark {
  fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
    value.as_str()?.parse::<FileMark>().map_err(|error| FromSqlError::Other(Box::new(error)))
  }
}

impl ToSql for FileMark {
  fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
    Ok(ToSqlOutput::Owned(self.to_string().into()))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_mark_round_trips() {
    for mark in [
      FileMark::agreed(0, 0),
      FileMark::agreed(548_405_248, 1_767_225_600_123_456_789),
      FileMark::due(12, -5),
      FileMark::new(u64::MAX, i64::MIN, true),
    ] {
      assert_eq!(mark.to_string().parse::<FileMark>().unwrap(), mark);
    }
  }

  #[test]
  fn a_mark_rejects_other_text() {
    for text in ["", "due:", "1", "1:", ":2", "a:1", "1:a", "due:1:2:3", "1:2 "] {
      assert!(text.parse::<FileMark>().is_err(), "{text:?} must not parse");
    }
  }

  #[test]
  fn a_missing_file_has_no_mark() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(FileMark::of(&dir.path().join("missing")).unwrap(), None);
  }

  #[test]
  fn a_file_gives_an_agreed_mark() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    fs::write(&path, b"abc").unwrap();
    let mark = FileMark::of(&path).unwrap().unwrap();
    assert_eq!(mark.size, 3);
    assert!(!mark.copy_due);
    assert!(mark.mtime_ns > 0);
  }
}
