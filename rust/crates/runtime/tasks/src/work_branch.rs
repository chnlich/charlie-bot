//! A work run's branch facts: the prefix of task branches, the landing base that a start point implies, and the reason
//! an assigned branch gives when it adds no commit past its creation point.
//!
//! The no-commit reason: two different facts produce that state, and the report must name the one that holds. A run that made no commit
//! leaves its worktree at the branch's tip. A run that committed on another branch (`git switch -c`, then a commit)
//! leaves its worktree on that branch, past the creation point, while the assigned branch stays where it was. The
//! landing reads only the assigned branch, so the second case is a commit the landing cannot see.

use std::path::Path;
use std::time::Duration;

use charliebot_core::git::{remote_ref, strip_remote_ref};

use crate::git;

const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The name prefix of every branch a task dispatch creates. Such a branch is where a task's worktree starts when a
/// later task continues from it, and it is never a landing base.
pub(crate) const TASK_BRANCH_PREFIX: &str = "charliebot/task-";

/// The landing base of a work run whose start point is `base`. A task branch is a start point only: the work lands on
/// the repository's default branch, the base that a task dispatched without one lands on. Any other base is its own
/// landing base.
pub(crate) async fn land_base(repo_path: &Path, base: &str) -> anyhow::Result<String> {
  let branch = strip_remote_ref(base).unwrap_or(base);
  if !branch.starts_with(TASK_BRANCH_PREFIX) {
    return Ok(base.to_string());
  }
  let (default_branch, _) = git::git_remote_default_branch_and_tip(repo_path).await?;
  Ok(remote_ref(&default_branch))
}

/// The reason that `branch`, whose tip is `tip` and whose creation point is `creation`, adds no commit to its base. The
/// worktree's HEAD decides which fact holds: HEAD at the tip means the run made no commit on the branch.
pub(crate) async fn no_commit_reason(
  worktree: &Path,
  branch: &str,
  tip: &str,
  creation: &str,
) -> anyhow::Result<String> {
  let no_commit = format!(
    "the work run made no commit on {branch}: its tip {tip} holds no commit past its creation point {creation}"
  );
  let head = read(worktree, &["rev-parse", "HEAD"]).await?;
  if head == tip {
    return Ok(no_commit);
  }
  let head_branch = read(worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
  let on = if head_branch == "HEAD" { "a detached HEAD".to_string() } else { format!("branch {head_branch}") };
  let moved = git::git_rev_list_count_checked(worktree, &format!("{creation}..{head}")).await?;
  if moved == 0 {
    return Ok(format!("{no_commit}; the worktree holds {on} at {head}"));
  }
  Ok(format!(
    "the work run left its assigned branch {branch}: the worktree holds {on} at {head}, {moved} commit(s) past the \
     creation point {creation}, and {branch} holds none, so the landing cannot see the commit"
  ))
}

async fn read(worktree: &Path, args: &[&str]) -> anyhow::Result<String> {
  let (ok, out, err) = git::git_stdout(worktree, args, READ_TIMEOUT, "git rev-parse").await;
  anyhow::ensure!(ok, "git {} failed in {}: {err}", args.join(" "), worktree.display());
  Ok(out.trim().to_string())
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::land_base;

  #[tokio::test]
  async fn a_base_that_is_not_a_task_branch_is_its_own_landing_base() {
    // No git runs for these bases, so the repository path need not exist.
    for base in ["main", "origin/main", "origin/dev", "improve/CHN-860"] {
      assert_eq!(land_base(Path::new("/nonexistent/repo"), base).await.expect("no lookup runs"), base);
    }
  }
}
