//! A work run's branch facts: the prefix of task branches, the landing base that a start point implies, the commits a
//! branch delivers, and the reason an assigned branch gives when it adds no commit past its creation point.
//!
//! A branch started from a task branch delivers that task's inherited commits when it adds none of its own: a
//! continuation with no commit of its own still delivers them, until the base holds them.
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

/// The subject of a branch's creation reflog entry, before the name of its start point.
const CREATED_FROM: &str = "branch: Created from ";

/// The name prefix of every branch a task dispatch creates. Such a branch is where a task's worktree starts when a
/// later task continues from it, and it is never a landing base.
pub(crate) const TASK_BRANCH_PREFIX: &str = "charliebot/task-";

/// Whether `branch` was created from a task branch: its creation reflog entry names one, as `origin/charliebot/task-…`
/// after a dispatch from a published task branch. A start point that is a base or a sha is not one.
pub(crate) async fn created_from_task_branch(repo: &Path, branch: &str) -> anyhow::Result<bool> {
  let reference = format!("refs/heads/{branch}");
  let (ok, output, err) =
    git::git_stdout(repo, &["reflog", "show", "--format=%gs", &reference], READ_TIMEOUT, "git reflog show").await;
  anyhow::ensure!(ok, "git reflog show {reference} failed in {}: {err}", repo.display());
  // The reflog lists its newest entry first, so the last line is the creation.
  let start = output.lines().last().and_then(|line| line.strip_prefix(CREATED_FROM));
  Ok(start.is_some_and(|start| strip_remote_ref(start).unwrap_or(start).starts_with(TASK_BRANCH_PREFIX)))
}

/// The commits a work branch delivers to `base`. A branch that adds commits past its creation point delivers those. A
/// branch started from a task branch that adds none delivers the inherited commits that `base` does not hold, so a
/// commit the base holds by ancestry or as a patch-equivalent does not count. Any other branch that adds none delivers
/// nothing.
pub(crate) async fn delivered_commit_count(
  repo: &Path,
  branch: &str,
  base: &str,
  creation: &str,
) -> anyhow::Result<i64> {
  let own = git::git_rev_list_count_checked(repo, &format!("{creation}..{branch}")).await?;
  if own > 0 || !created_from_task_branch(repo, branch).await? {
    return Ok(own);
  }
  unlanded_commit_count(repo, base, branch).await
}

/// The commits `head` adds that `base` does not hold. `git cherry` marks a commit `+` when `base` has no
/// patch-equivalent of it.
async fn unlanded_commit_count(repo: &Path, base: &str, head: &str) -> anyhow::Result<i64> {
  let (ok, output, err) = git::git_stdout(repo, &["cherry", base, head], READ_TIMEOUT, "git cherry").await;
  anyhow::ensure!(ok, "git cherry {base} {head} failed in {}: {err}", repo.display());
  Ok(i64::try_from(output.lines().filter(|line| line.starts_with('+')).count())?)
}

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
