//! The crate's error type: the failure classes a caller acts on, and the result alias every operation returns.

use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};

/// The result every operation of this crate returns.
pub type Result<T> = std::result::Result<T, Error>;

/// A state-database refusal or failure.
///
/// [`Error::Unusable`] is the one class a caller rebuilds on: the file is damaged — SQLite reported it corrupt or
/// not a database, or `quick_check` found a problem — so no read or write on it can be trusted. Every other variant
/// reports a failure of an operation on a usable file: a lock, a full disk, a missing permission or an I/O error
/// leaves the file in place.
#[derive(Debug)]
pub enum Error {
  /// Storage rejected access or ran out of space. Leave the database in place.
  Storage(String),
  /// The database file is damaged: SQLite reported it corrupt or not a database, or `PRAGMA quick_check` reported
  /// damage. The caller may rebuild the file from the session store; this crate deletes and renames nothing.
  Unusable(String),
  /// An operation failed: a job's own error, a bad argument, or a group commit that SQLite refused.
  Failure(String),
  /// SQLite itself failed on a single connection (a read, or a job's own statement).
  Sqlite(rusqlite::Error),
  /// A file operation failed, such as reading the file a [`crate::FileMark`] describes.
  Io(std::io::Error),
  /// The database was closed, or a write was attempted after [`crate::StateDb::close`].
  Closed,
  /// The writer thread stopped, so queued and in-flight writes cannot complete. Every caller it served was answered
  /// with this error.
  WriterStopped,
}

impl Error {
  pub(crate) fn storage(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::*;
    matches!(error.sqlite_error_code(), Some(DiskFull | PermissionDenied | ReadOnly | CannotOpen))
  }

  /// Whether `error` is SQLite's answer that the file is corrupt or not a database — the only SQLite failures
  /// that mean damage. A lock, a full disk, a permission or an I/O error is not damage.
  pub(crate) fn damage(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    matches!(error.sqlite_error_code(), Some(DatabaseCorrupt | NotADatabase))
  }

  /// Whether this error means the file itself is damaged: SQLite reported it corrupt or not a database, or a
  /// quick_check found a problem. A lock, a full disk, a missing permission or an I/O error is not damage.
  pub fn is_damage(&self) -> bool {
    match self {
      Self::Unusable(_) => true,
      Self::Sqlite(error) => Self::damage(error),
      _ => false,
    }
  }

  /// Construct an unusable-file error with its message.
  pub fn unusable(message: impl Into<String>) -> Self {
    Self::Unusable(message.into())
  }

  /// Construct a failure with its message. Jobs return this for their own refusals.
  pub fn failure(message: impl Into<String>) -> Self {
    Self::Failure(message.into())
  }
}

impl Display for Error {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    match self {
      Self::Storage(message) | Self::Unusable(message) | Self::Failure(message) => {
        f.write_str(message)
      }
      Self::Sqlite(error) => write!(f, "sqlite: {error}"),
      Self::Io(error) => write!(f, "io: {error}"),
      Self::Closed => f.write_str("the state database is closed"),
      Self::WriterStopped => f.write_str("the state database writer stopped"),
    }
  }
}

impl StdError for Error {
  fn source(&self) -> Option<&(dyn StdError + 'static)> {
    match self {
      Self::Sqlite(error) => Some(error),
      Self::Io(error) => Some(error),
      _ => None,
    }
  }
}

impl From<rusqlite::Error> for Error {
  fn from(error: rusqlite::Error) -> Self {
    if Self::storage(&error) {
      return Self::Storage(error.to_string());
    }
    Self::Sqlite(error)
  }
}

impl From<std::io::Error> for Error {
  fn from(error: std::io::Error) -> Self {
    Self::Io(error)
  }
}
