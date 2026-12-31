//! The session-path removal hook: the one function that deletes a path inside a session's storage, registered once at
//! server startup by the package that owns the usage capture.
//!
//! The disk sweep's `run_files` class decides which paths to delete, and this function performs each deletion. The
//! function checks, before it removes a path of a run, that the run's usage is captured, so a sweep never deletes usage
//! that no capture has read. It removes a session's pre-land checkout unless the check's lock is held. The sweep reads this hook instead of importing the package that registers it. While
//! none is registered, the sweep refuses to select `run_files`.

use std::path::Path;

/// What the removal did with a path it did not fail on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPathRemoval {
  Removed,
  /// A guard keeps the path, which stays as it was.
  Kept(RemovalGuard),
}

/// The guard that keeps a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalGuard {
  NoRunRecord,
  RunNotEnded,
  NoConclusion,
  UsageNotCaptured,
}

impl RemovalGuard {
  /// The reason code the disk sweep records and counts for a path this guard keeps.
  pub fn code(self) -> &'static str {
    match self {
      Self::NoRunRecord => "no-run-record",
      Self::RunNotEnded => "run-not-ended",
      Self::NoConclusion => "no-conclusion",
      Self::UsageNotCaptured => "usage-not-captured",
    }
  }
}

/// The removal of one path inside the sessions of the profile home `home`. The path must lie in a run directory of a
/// session under that home, or be the pre-land checkout of one. A file or a directory tree is removed as one entry; a symbolic link is removed as a link.
/// An error is a failed removal: an unreadable record or ledger, a refused delete, or a path the removal never takes.
pub type SessionPathRemovalFn = fn(home: &Path, path: &Path) -> anyhow::Result<SessionPathRemoval>;
