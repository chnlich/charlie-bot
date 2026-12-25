//! The queue's site: the repository a queue lives in, and the limit of each git read of its origin. This module is a leaf
//! that the queue's other modules use, so it imports none of them.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

pub(super) const GIT_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const PUSH_TIMEOUT: Duration = Duration::from_secs(120);

/// The repository a queue lives in: the worktree whose `origin` holds the refs, and the limit of each git call that
/// reads origin.
#[derive(Clone, Debug)]
pub struct Site {
  pub worktree: PathBuf,
  pub(super) read_limit: Duration,
  /// Held by each queue push of this site and its clones until its git process ends (`push_process`).
  pub(super) pushing: Arc<Mutex<()>>,
}

/// The outcome of one push of changes: all applied, or refused with git's stderr.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pushed {
  Done,
  Refused(String),
}
