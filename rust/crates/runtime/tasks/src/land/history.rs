//! First-parent merge detection for landing without losing merged ancestry.

use std::path::Path;

use super::shared::{CommitMessage, GIT_READ_TIMEOUT, parse_commit_messages};
use crate::git;

pub(super) async fn commits_for_views(worktree: &Path, base_ref: &str) -> anyhow::Result<Vec<CommitMessage>> {
  let range = format!("{base_ref}..HEAD");
  let (ok, out, err) =
    git::git_stdout(worktree, &["log", "-z", "--format=%s%n%b", &range], GIT_READ_TIMEOUT, "git log").await;
  if !ok {
    anyhow::bail!("git log {range} failed in {}: {err}", worktree.display());
  }
  Ok(parse_commit_messages(&out))
}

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

pub(super) async fn refuse_rebase_of_merge(worktree: &Path, base_ref: &str) -> anyhow::Result<()> {
  if has_merge(worktree, base_ref).await? {
    anyhow::bail!(
      "the branch contains a merge and {base_ref} has moved; merge {base_ref} into the task branch, resolve any \
       conflicts, and run charliebot land again"
    );
  }
  Ok(())
}
