//! A work run's branch facts: the prefix of task branches, the landing base that a start point implies (see `owner`),
//! the commits the run made on its branch (see `provenance`), the commits a branch delivers, and the reason an assigned
//! branch gives when the run made no commit of its own.
//!
//! A branch started from a task branch delivers that task's inherited commits when the run makes none of its own: a
//! continuation with no commit of its own still delivers them, until the base holds them. A reset of the branch drops
//! them, so a reset continuation delivers nothing.
//!
//! The no-commit reason: two different facts produce that state, and the report must name the one that holds. A run that
//! made no commit leaves its worktree at the branch's tip. A run that committed on another branch (`git switch -c`, then
//! a commit) leaves its worktree on that branch, past the creation point, while the assigned branch stays where it was.
//! The landing reads only the assigned branch, so the second case is a commit the landing cannot see.

mod owner;
mod provenance;

use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use charliebot_core::git::{head_abbrev_args, heads_ref, object_id_args, strip_remote_ref};

use crate::git;

pub(crate) use owner::{LandingBaseRefusal, landing_base};
pub(crate) use provenance::{held_commits_after, own_commits};

const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The subject of a branch's creation reflog entry, before the name of its start point.
const CREATED_FROM: &str = "branch: Created from ";

/// The name prefix of every branch a task dispatch creates. Such a branch is where a task's worktree starts when a
/// later task continues from it, and it is never a landing base: its landing base is its owner's base.
pub(crate) const TASK_BRANCH_PREFIX: &str = "charliebot/task-";

/// Whether `branch` was created from a task branch: its creation reflog entry names one, as `origin/charliebot/task-…`
/// after a dispatch from a published task branch. A start point that is a base or a sha is not one.
pub(crate) async fn created_from_task_branch(repo: &Path, branch: &str) -> anyhow::Result<bool> {
  let reference = heads_ref(branch);
  let (ok, output, err) = git::git_stdout(
    repo,
    &["reflog", "show", "--format=%gs", &reference],
    READ_TIMEOUT,
    "git reflog show",
  )
  .await;
  anyhow::ensure!(ok, "git reflog show {reference} failed in {}: {err}", repo.display());
  // The reflog lists its newest entry first, so the last line is the creation.
  let start = output.lines().last().and_then(|line| line.strip_prefix(CREATED_FROM));
  Ok(
    start.is_some_and(|start| {
      strip_remote_ref(start).unwrap_or(start).starts_with(TASK_BRANCH_PREFIX)
    }),
  )
}

/// The commits a work branch delivers to `base`. A branch whose run made commits of its own delivers those (see
/// `provenance`). A branch started from a task branch that made none, and that no reset dropped, delivers the inherited
/// commits that `base` does not hold, so a commit the base holds by ancestry or as a patch-equivalent does not count.
/// Any other branch delivers nothing.
pub(crate) async fn delivered_commit_count(
  repo: &Path,
  branch: &str,
  base: &str,
) -> anyhow::Result<i64> {
  let tip = git::git_rev_parse(repo, branch)
    .await
    .with_context(|| format!("branch {branch} does not resolve in {}", repo.display()))?;
  let own = own_commits(repo, branch, &tip, base).await?;
  if own.count > 0 || own.reset || !created_from_task_branch(repo, branch).await? {
    return Ok(own.count);
  }
  unlanded_commit_count(repo, base, branch).await
}

/// The commits `head` adds that `base` does not hold. `git cherry` marks a commit `+` when `base` has no
/// patch-equivalent of it.
async fn unlanded_commit_count(repo: &Path, base: &str, head: &str) -> anyhow::Result<i64> {
  let (ok, output, err) =
    git::git_stdout(repo, &["cherry", base, head], READ_TIMEOUT, "git cherry").await;
  anyhow::ensure!(ok, "git cherry {base} {head} failed in {}: {err}", repo.display());
  Ok(i64::try_from(output.lines().filter(|line| line.starts_with('+')).count())?)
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
    "the work run made no commit on {branch}: its tip {tip} is not a commit the run made, so the branch adds no commit"
  );
  let head = read(worktree, &object_id_args(&["HEAD"])).await?;
  if head == tip {
    return Ok(no_commit);
  }
  let head_branch = read(worktree, &head_abbrev_args()).await?;
  let on = if head_branch == "HEAD" {
    "a detached HEAD".to_string()
  } else {
    format!("branch {head_branch}")
  };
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
