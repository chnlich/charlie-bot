//! The queue's site: the repository a queue lives in, and the limit of each git read of its origin. This module is a leaf
//! that the queue's other modules use, so it imports none of them.

use std::path::PathBuf;
use std::time::Duration;

pub(super) const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// The repository a queue lives in: the worktree whose `origin` holds the refs, and the limit of each git call that
/// reads origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
  pub worktree: PathBuf,
  pub(super) read_limit: Duration,
}
