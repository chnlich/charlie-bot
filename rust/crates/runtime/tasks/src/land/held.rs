//! Whether main still holds what a landing wrote: the head's change is held, or main has reverted the write and the
//! rebase replays it.

use std::path::Path;

use anyhow::Context as _;

use super::record::LandingRecord;
use super::shared::GIT_WRITE_TIMEOUT;
use super::{history, merge_check, squash};

/// Whether `base_ref` holds the change of the head that `record` wrote. Either the base has each commit's patch and
/// merging the head onto it leaves its tree unchanged, or the head merged onto the base that the write replaced is the
/// write's tree. The patches alone miss a revert. The tree alone misses a later commit that takes back part of a change
/// that main holds under another sha. The caller has ruled out a reverted write (`write_reverted`).
pub(super) async fn main_holds_head(
  worktree: &Path,
  base_ref: &str,
  record: &LandingRecord,
) -> anyhow::Result<bool> {
  if !history::has_unlanded_commits(worktree, base_ref).await?
    && squash::merges_to_tree_of(worktree, base_ref, base_ref).await?
  {
    return Ok(true);
  }
  let base = record
    .base_before
    .as_deref()
    .context("a record written to main names no base before the write")?;
  squash::merges_to_tree_of(worktree, base, &record.sha).await
}

/// Whether main undid the write of `record`: `base_ref`'s history holds the written commit, and applying that write
/// (`base_before` to `sha`) to the base merges cleanly and changes its tree. A conflict means main has since changed the
/// same lines, which is not read as a revert. A commit that main never held is not reverted: `standing` settles it.
pub(super) async fn write_reverted(
  worktree: &Path,
  base_ref: &str,
  record: &LandingRecord,
) -> anyhow::Result<bool> {
  let Some(before) = record.base_before.as_deref() else {
    return Ok(false);
  };
  if !history::is_ancestor(worktree, &record.sha, base_ref).await? {
    return Ok(false);
  }
  let merge_base = format!("--merge-base={before}");
  let merge = merge_check::merge_tree(
    worktree,
    &[&merge_base, base_ref, &record.sha],
    GIT_WRITE_TIMEOUT,
    "applying the written change to the base",
  )
  .await?;
  Ok(merge.conflicted.is_empty() && merge.tree != merge_check::head_tree(worktree, base_ref).await?)
}

/// A reverted write that sits in main's history is reachable from the base, so a plain rebase would leave it out: the
/// rebase then replays from the base that the write replaced. A branch that has since moved past the revert needs no
/// replay, and one would apply main's own commits again.
/// Returns that base, or `None` for a plain rebase.
pub(super) async fn replay_from(
  worktree: &Path,
  base_ref: &str,
  written: Option<&LandingRecord>,
  reverted: bool,
) -> anyhow::Result<Option<String>> {
  Ok(match written {
    Some(record) if reverted && history::is_ancestor(worktree, &record.sha, "HEAD").await? => {
      let forked = history::merge_base(worktree, "HEAD", base_ref).await?;
      let past_revert = write_reverted(worktree, &forked, record).await?;
      record.base_before.clone().filter(|_| !past_revert)
    }
    _ => None,
  })
}
