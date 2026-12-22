//! Branch-history reads of a landing: whether the branch holds a merge, whether it already holds the base's tip,
//! whether it holds commits the base lacks, and the commits whose `View:` lines the landing checks.

use std::path::Path;

use charliebot_core::git::{ancestry_args, merge_base_args};

use super::shared::{CommitMessage, GIT_READ_TIMEOUT, parse_commit_messages};
use crate::git;

pub(super) async fn commits_for_views(
  worktree: &Path,
  base_ref: &str,
) -> anyhow::Result<Vec<CommitMessage>> {
  let range = format!("{base_ref}..HEAD");
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["log", "-z", "--format=%s%n%b", &range],
    GIT_READ_TIMEOUT,
    "git log",
  )
  .await;
  if !ok {
    anyhow::bail!("git log {range} failed in {}: {err}", worktree.display());
  }
  Ok(parse_commit_messages(&out))
}

/// Whether the branch holds a merge on its first-parent path past `base_ref`.
pub(super) async fn has_merge(worktree: &Path, base_ref: &str) -> anyhow::Result<bool> {
  let range = format!("{base_ref}..HEAD");
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["rev-list", "--first-parent", "--merges", "--max-count=1", &range],
    GIT_READ_TIMEOUT,
    "git rev-list",
  )
  .await;
  if !ok {
    anyhow::bail!("git rev-list {range} failed in {}: {err}", worktree.display());
  }
  Ok(!out.trim().is_empty())
}

/// Whether `HEAD` holds a commit whose patch `base_ref` lacks. `git cherry` marks a commit whose patch the base already
/// holds with `-`, so a commit that landed under another sha reads as landed.
pub(super) async fn has_unlanded_commits(worktree: &Path, base_ref: &str) -> anyhow::Result<bool> {
  let (ok, out, err) =
    git::git_stdout(worktree, &["cherry", base_ref, "HEAD"], GIT_READ_TIMEOUT, "git cherry").await;
  if !ok {
    anyhow::bail!("git cherry {base_ref} HEAD failed in {}: {err}", worktree.display());
  }
  Ok(out.lines().any(|line| line.starts_with('+')))
}

/// Whether HEAD holds `base_ref`'s tip, so the base has not moved past the branch.
pub(super) async fn holds_base_tip(worktree: &Path, base_ref: &str) -> anyhow::Result<bool> {
  is_ancestor(worktree, base_ref, "HEAD").await
}

/// Whether `ancestor` is reachable from `descendant`. Exit 1 without stderr means "not an ancestor"; any other failure
/// of the check is an error.
pub(super) async fn is_ancestor(
  worktree: &Path,
  ancestor: &str,
  descendant: &str,
) -> anyhow::Result<bool> {
  let (ok, _, err) = git::git_stdout(
    worktree,
    &ancestry_args(ancestor, descendant),
    GIT_READ_TIMEOUT,
    "git merge-base",
  )
  .await;
  if ok {
    return Ok(true);
  }
  if err.trim().is_empty() {
    return Ok(false);
  }
  anyhow::bail!("git merge-base --is-ancestor {ancestor} {descendant} failed: {err}")
}

/// The newest commit that `left` and `right` both hold.
pub(super) async fn merge_base(worktree: &Path, left: &str, right: &str) -> anyhow::Result<String> {
  let (ok, out, err) =
    git::git_stdout(worktree, &merge_base_args(left, right), GIT_READ_TIMEOUT, "git merge-base")
      .await;
  if !ok {
    anyhow::bail!("git merge-base {left} {right} failed in {}: {err}", worktree.display());
  }
  Ok(out.trim().to_string())
}

/// The first `count` commits of `range`'s first-parent history, newest first. `range` is a revision, or
/// `base..tip` for the commits that `tip` holds past `base`.
pub(super) async fn first_parent_commits(
  worktree: &Path,
  range: &str,
  count: usize,
) -> anyhow::Result<Vec<String>> {
  let max = format!("--max-count={count}");
  rev_list(worktree, &["--first-parent", &max, range]).await
}

/// The commits of `range`'s first-parent history, oldest first and without a cap. A capped walk keeps the newest
/// commits, so the oldest commit after a base would be lost.
pub(super) async fn first_parent_commits_oldest(
  worktree: &Path,
  range: &str,
) -> anyhow::Result<Vec<String>> {
  rev_list(worktree, &["--first-parent", "--reverse", range]).await
}

async fn rev_list(worktree: &Path, args: &[&str]) -> anyhow::Result<Vec<String>> {
  let mut argv = vec!["rev-list"];
  argv.extend_from_slice(args);
  let (ok, out, err) = git::git_stdout(worktree, &argv, GIT_READ_TIMEOUT, "git rev-list").await;
  if !ok {
    anyhow::bail!("git rev-list {} failed in {}: {err}", args.join(" "), worktree.display());
  }
  Ok(out.lines().map(str::to_string).collect())
}
