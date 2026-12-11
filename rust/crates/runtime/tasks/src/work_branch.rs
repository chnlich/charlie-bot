//! The reason a work run's assigned branch gives when it adds no commit past its creation point.
//!
//! Two different facts produce that state, and the report must name the one that holds. A run that made no commit
//! leaves its worktree at the branch's tip. A run that committed on another branch (`git switch -c`, then a commit)
//! leaves its worktree on that branch, past the creation point, while the assigned branch stays where it was. The
//! landing reads only the assigned branch, so the second case is a commit the landing cannot see.

use std::path::Path;
use std::time::Duration;

use crate::git;

const READ_TIMEOUT: Duration = Duration::from_secs(30);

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
