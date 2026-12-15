//! The queue's reads of origin. A read that fails for a reason a later read may clear is a `TransientRead`, which a
//! waiting entry keeps its place through; a permission refusal is not transient and ends the wait at once.

use std::path::PathBuf;
use std::time::Duration;

use super::site::{GIT_TIMEOUT, Site};
use crate::git;
use crate::land_push::{PushRejection, push_rejection_kind};

impl Site {
  /// The site of `worktree`, read with the production limit.
  pub fn new(worktree: PathBuf) -> Self {
    Self { worktree, read_limit: GIT_TIMEOUT }
  }

  /// The site of `worktree`, whose reads of origin end at `read_limit`. A test shortens the limit with it.
  pub fn with_read_limit(worktree: PathBuf, read_limit: Duration) -> Self {
    Self { worktree, read_limit }
  }

  /// Runs one git read of origin. A failure is a `TransientRead` unless it is a permission refusal.
  pub(super) async fn read_remote(&self, args: &[&str], label: &str) -> anyhow::Result<String> {
    let (ok, out, err) = git::git_stdout(&self.worktree, args, self.read_limit, label).await;
    if !ok {
      return Err(read_failure(format!("{label} failed in {}: {err}", self.worktree.display()), &err));
    }
    Ok(out)
  }
}

/// A failed read of the queue remote that a later read may clear: a timeout, a dropped connection, or any failure that
/// is not a permission refusal. A waiting entry keeps its place through it and reads again at its next poll; the wait
/// ends on it only at its bound.
#[derive(Debug)]
pub(crate) struct TransientRead(String);

impl std::fmt::Display for TransientRead {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for TransientRead {}

/// The error of a failed read of the queue remote, whose git text is `stderr`. A permission refusal is not transient:
/// no later read clears it, so it is a plain error that ends the wait at once.
pub(super) fn read_failure(message: String, stderr: &str) -> anyhow::Error {
  if matches!(push_rejection_kind(stderr), PushRejection::Auth) { anyhow::anyhow!(message) } else { transient(message) }
}

/// The error of a read of the queue remote that a later read may clear. The wait keeps its entry through it.
pub(super) fn transient(message: String) -> anyhow::Error {
  anyhow::Error::new(TransientRead(message))
}
