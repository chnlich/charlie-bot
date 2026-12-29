//! The scratch worktree a queued landing works in: a detached checkout at the queued commit, made under the task's
//! repository and removed when its guard drops.
//!
//! The queued command rebases and pushes in this checkout, never in the session's worktree, so the session's checkout,
//! edits and commits cannot stop a landing that waits in the queue. The checkout is detached, so it
//! holds no branch, and it lives under the home's state directory, outside the task worktree directory that the
//! disk sweep reads.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use charliebot_core::git::{worktree_prune_args, worktree_remove_forced_args};
use charliebot_core::home::state_dir;
use charliebot_core::repo_worktree_lock::{self, SetAside};
use uuid::Uuid;

use crate::git;

/// The directory under the home's state directory that holds the scratch worktrees.
const LANDING_WORKTREE_DIR_NAME: &str = "land-worktrees";
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a drop waits for the worktree lock. A drop blocks its thread, so this stays short.
const DROP_LOCK_WAIT: Duration = Duration::from_secs(5);

/// The directory that holds every scratch worktree of the home.
pub fn root_in(home: &Path) -> PathBuf {
  state_dir(home).join(LANDING_WORKTREE_DIR_NAME)
}

/// A detached worktree of `repo` at one commit. A caller that reaches its end calls [`LandingWorktree::remove`].
/// Dropping the guard removes the worktree on every other exit path, a panic included; a removal that fails is logged,
/// because a drop cannot return an error.
#[derive(Debug)]
pub struct LandingWorktree {
  repo: PathBuf,
  path: PathBuf,
}

impl LandingWorktree {
  /// Adds a detached worktree of `repo` at `commit` under `root`, named by a fresh UUID so no two landings share one.
  pub async fn add(repo: &Path, root: &Path, commit: &str) -> anyhow::Result<Self> {
    std::fs::create_dir_all(root)
      .with_context(|| format!("could not create {}", root.display()))?;
    let path = root.join(Uuid::new_v4().to_string());
    let lock = repo_worktree_lock::lock(repo).await?;
    git::git_add_detached_releasing(lock, repo, &path, commit).await?;
    Ok(Self { repo: repo.to_path_buf(), path })
  }

  pub fn path(&self) -> &Path {
    &self.path
  }

  /// Removes the worktree, waiting for the worktree lock without blocking the runtime. A lock that stays held leaves
  /// the removal to the drop.
  pub async fn remove(self) {
    match repo_worktree_lock::lock(&self.repo).await {
      Ok(lock) => {
        let aside = self.unregister();
        drop(lock);
        self.delete_files(aside);
      }
      Err(error) => {
        tracing::error!(target: "charliebot_tasks", path = %self.path.display(), %error, "landing_worktree_lock_failed");
      }
    }
  }

  /// Moves the files away and drops git's record, for a caller that holds the worktree lock.
  fn unregister(&self) -> Option<SetAside> {
    let path = self.path.display().to_string();
    let aside = SetAside::take(&self.path).unwrap_or_else(|error| {
      tracing::error!(target: "charliebot_tasks", path = %path, %error, "landing_worktree_remove_failed");
      None
    });
    if aside.is_some()
      && let Err(error) = git_sync(&self.repo, &worktree_remove_forced_args(&path))
    {
      tracing::error!(target: "charliebot_tasks", path = %path, error = %error, "landing_worktree_remove_failed");
    }
    if let Err(error) = git_sync(&self.repo, &worktree_prune_args()) {
      tracing::error!(
        target: "charliebot_tasks",
        repo = %self.repo.display(),
        error = %error,
        "landing_worktree_prune_failed"
      );
    }
    aside
  }

  /// Deletes the files, with the worktree lock released. The path is this guard's own, so a directory that could not
  /// be moved away goes where it is.
  fn delete_files(&self, aside: Option<SetAside>) {
    if let Some(aside) = aside
      && let Err(error) = aside.delete()
    {
      tracing::error!(target: "charliebot_tasks", path = %self.path.display(), %error, "landing_worktree_dir_remove_failed");
    }
    if self.path.exists()
      && let Err(error) = std::fs::remove_dir_all(&self.path)
    {
      tracing::error!(target: "charliebot_tasks", path = %self.path.display(), %error, "landing_worktree_dir_remove_failed");
    }
  }
}

impl Drop for LandingWorktree {
  fn drop(&mut self) {
    if !self.path.exists() {
      return;
    }
    let aside = match repo_worktree_lock::lock_blocking(&self.repo, DROP_LOCK_WAIT) {
      Ok(_lock) => self.unregister(),
      Err(error) => {
        // The files go without git. The next prune of the repository drops the record that stays.
        tracing::error!(target: "charliebot_tasks", path = %self.path.display(), %error, "landing_worktree_lock_failed");
        None
      }
    };
    self.delete_files(aside);
  }
}

/// Runs `git -C <repo> <args>` and returns git's stderr when it fails. A drop cannot await, so this is the synchronous
/// form of the call.
fn git_sync(repo: &Path, args: &[&str]) -> Result<(), String> {
  let output = charliebot_core::git::output_bounded(repo, args, &[], WRITE_TIMEOUT)
    .map_err(|error| error.to_string())?
    .ok_or_else(|| format!("git timed out after {} s", WRITE_TIMEOUT.as_secs()))?;
  if output.status.success() {
    Ok(())
  } else {
    Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
  }
}
