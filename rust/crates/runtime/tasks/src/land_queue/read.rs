//! The queue's reads of origin. A read that fails for a reason a later read may clear is a `TransientRead`, which a
//! waiting entry keeps its place through; a permission refusal or a missing ref is not transient and ends the wait at
//! once.

use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::time::Duration;

use super::site::{GIT_TIMEOUT, Site};
use crate::git;
use crate::land_push::{PushRejection, push_rejection_kind};

impl Site {
  /// The site of `worktree`, read with the production limit.
  pub fn new(worktree: PathBuf) -> Self {
    Self::with_read_limit(worktree, GIT_TIMEOUT)
  }

  /// The site of `worktree`, whose reads of origin end at `read_limit`. A test shortens the limit with it.
  pub fn with_read_limit(worktree: PathBuf, read_limit: Duration) -> Self {
    Self { worktree, read_limit, pushing: Default::default() }
  }

  /// Runs one git read of origin, retried while it fails on a passing fetch cause. A failure is a `TransientRead`
  /// unless `read_failure` classes it as a refusal.
  pub(super) async fn read_remote(&self, args: &[&str], label: &str) -> anyhow::Result<String> {
    let (ok, out, err) = crate::fetch_retry::retry_fetch(
      crate::fetch_retry::FETCH_RETRY_PAUSE,
      crate::fetch_retry::is_passing_fetch_failure,
      || git::git_stdout(&self.worktree, args, self.read_limit, label),
    )
    .await;
    if !ok {
      return Err(read_failure(
        format!("{label} failed in {}: {err}", self.worktree.display()),
        &err,
      ));
    }
    Ok(out)
  }
}

/// A failed read of the queue remote that a later read may clear: a timeout, a dropped connection, or any failure that
/// is not a permission refusal or a missing ref. A waiting entry keeps its place through it and reads again at its next
/// poll; the wait ends on it only at its bound.
#[derive(Debug)]
pub(crate) struct TransientRead(String);

impl Display for TransientRead {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    f.write_str(&self.0)
  }
}

impl std::error::Error for TransientRead {}

/// stderr fragments of a ref or commit that origin does not have. No later read of the same name clears it.
const MISSING_REF_MARKERS: [&str; 2] = ["couldn't find remote ref", "not our ref"];

/// The error of a failed read of the queue remote, whose git text is `stderr`. A permission refusal or a missing ref is
/// not transient: no later read clears it, so it is a plain error that ends the wait at once.
pub(super) fn read_failure(message: String, stderr: &str) -> anyhow::Error {
  let lowered = stderr.to_lowercase();
  let permanent = matches!(push_rejection_kind(stderr), PushRejection::Auth)
    || MISSING_REF_MARKERS.iter().any(|marker| lowered.contains(marker));
  if permanent { anyhow::anyhow!(message) } else { transient(message) }
}

/// The error of a read of the queue remote that a later read may clear. The wait keeps its entry through it.
pub(super) fn transient(message: String) -> anyhow::Error {
  anyhow::Error::new(TransientRead(message))
}

#[cfg(test)]
mod tests {
  use super::{TransientRead, read_failure};

  fn is_transient(stderr: &str) -> bool {
    read_failure(String::new(), stderr).is::<TransientRead>()
  }

  /// A missing ref or commit and a permission refusal end a read at once; a timeout and a dropped connection do not.
  #[test]
  fn a_missing_ref_or_a_refusal_is_not_transient() {
    assert!(!is_transient("fatal: couldn't find remote ref refs/land-queue/x"));
    assert!(!is_transient("fatal: remote error: upload-pack: not our ref 0123abcd"));
    assert!(!is_transient("git@github.com: Permission denied (publickey)."));
    assert!(is_transient("fatal: unable to access: Operation timed out"));
    assert!(is_transient("fatal: the remote end hung up unexpectedly"));
  }
}
