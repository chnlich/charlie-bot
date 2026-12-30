//! The delegation check's removal step: the worktree a check run created and the branch it made, removed from the
//! runtime clone once no live run of the check session uses them. The switch reads the session's runs and decides; this
//! subcommand does the two git steps.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio, exit};

use anyhow::{Context as _, Result};
use charliebot_cli_common::exit::CliExit;
use charliebot_core::git::{GIT_PROGRAM, heads_ref, ref_exists_args, worktree_remove_forced_args};
use charliebot_core::repo_worktree_lock::{self, SetAside};

use super::common::exact;

/// `delegation-remove REPO WORKTREE BRANCH`: removes WORKTREE and BRANCH from REPO when each exists. An empty argument
/// names nothing. A removal that fails prints its step as `step cleanup failed: <git command>` and exits 1.
pub fn remove(args: &[OsString]) -> Result<(), CliExit> {
  let [repo, worktree, branch] = exact::<3>(args)?;
  let step = remove_worktree_and_branch(&repo, &worktree, &branch)
    .map_err(|error| CliExit::error(error.to_string()))?;
  if let Some(failed) = step {
    println!("step cleanup failed: {failed}");
    exit(1);
  }
  Ok(())
}

/// The first git step that failed, named as the log names it, or `None` when both steps passed.
fn remove_worktree_and_branch(repo: &str, worktree: &str, branch: &str) -> Result<Option<String>> {
  if !worktree.is_empty() && Path::new(worktree).exists() {
    let lock = repo_worktree_lock::lock_blocking(Path::new(repo), repo_worktree_lock::WAIT)?;
    let aside = SetAside::take(Path::new(worktree))?;
    let status = Command::new(GIT_PROGRAM)
      .args(["-C", repo])
      .args(worktree_remove_forced_args(worktree))
      .status()
      .context("run git worktree remove")?;
    if !status.success() {
      if let Some(aside) = aside {
        aside.restore().with_context(|| format!("put {worktree} back"))?;
      }
      return Ok(Some(format!("git worktree remove {worktree}")));
    }
    drop(lock);
    if let Some(aside) = aside {
      aside.delete()?;
    }
  }
  if !branch.is_empty() && branch_exists(repo, branch)? {
    let status = Command::new(GIT_PROGRAM)
      .args(["-C", repo, "branch", "-D", branch])
      .stdout(Stdio::null())
      .status()
      .context("run git branch -D")?;
    if !status.success() {
      return Ok(Some(format!("git branch -D {branch}")));
    }
  }
  Ok(None)
}

fn branch_exists(repo: &str, branch: &str) -> Result<bool> {
  let status = Command::new(GIT_PROGRAM)
    .args(["-C", repo])
    .args(ref_exists_args(&heads_ref(branch)))
    .status()
    .context("run git show-ref")?;
  Ok(status.success())
}
