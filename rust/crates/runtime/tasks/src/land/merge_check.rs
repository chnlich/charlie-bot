//! The merge that a review's landing checks a moved head against. `git merge-tree` merges the reviewed change onto the
//! head's base, and writes the tree of that merge in the object store: a path that the merge conflicts on keeps its
//! conflicted content there, and the merge names those paths. Both checks read the merge: a clean rebase must equal it
//! (`review_rebase`), and a conflict resolution must differ from the rebase onto the base only at the conflicting paths
//! (`final_review`).

use std::path::Path;

use super::history;
use super::shared::GIT_READ_TIMEOUT;
use crate::git;

/// The tree of the merge, and the paths that it conflicts on. The conflicted list is empty when the merge is clean.
pub(super) struct Merge {
  pub tree: String,
  pub conflicted: Vec<String>,
}

/// Merges `reviewed` onto `head`'s base. The change is `reviewed` merged over its own merge base with `base_ref`, so a
/// main that moved elsewhere leaves it as it was.
pub(super) async fn reviewed_onto_head_base(
  worktree: &Path,
  reviewed: &str,
  head: &str,
  base_ref: &str,
) -> anyhow::Result<Merge> {
  let head_base = history::merge_base(worktree, head, base_ref).await?;
  reviewed_onto(worktree, reviewed, &head_base, base_ref).await
}

/// Merges `reviewed` onto the tip of `base_ref`: the rebase of `reviewed` onto the base branch as it is now.
pub(super) async fn reviewed_onto_base(worktree: &Path, reviewed: &str, base_ref: &str) -> anyhow::Result<Merge> {
  let base_tip = git::git_rev_parse(worktree, base_ref)
    .await
    .ok_or_else(|| anyhow::anyhow!("{base_ref} does not resolve in {}", worktree.display()))?;
  reviewed_onto(worktree, reviewed, &base_tip, base_ref).await
}

/// Merges `reviewed`, over its own merge base with `base_ref`, onto the commit `onto`.
async fn reviewed_onto(worktree: &Path, reviewed: &str, onto: &str, base_ref: &str) -> anyhow::Result<Merge> {
  let reviewed_base = history::merge_base(worktree, reviewed, base_ref).await?;
  merge_commits(worktree, &reviewed_base, onto, reviewed).await
}

/// Merges `theirs` into `ours` over `merge_base`. The merge runs in the object store, so the worktree and its index stay
/// as they are.
pub(super) async fn merge_commits(
  worktree: &Path,
  merge_base: &str,
  ours: &str,
  theirs: &str,
) -> anyhow::Result<Merge> {
  let base_arg = format!("--merge-base={merge_base}");
  let (_, out, err) = git::git_stdout(
    worktree,
    &["merge-tree", "--write-tree", "--name-only", "--no-messages", base_arg.as_str(), ours, theirs],
    GIT_READ_TIMEOUT,
    "git merge-tree",
  )
  .await;
  // The first line is the tree of the merge. A conflicting merge exits 1 and lists its conflicted paths after it.
  let mut lines = out.lines();
  let tree = lines.next().unwrap_or_default().trim().to_string();
  if tree.len() != 40 || !tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
    anyhow::bail!("merging {theirs} onto {ours} over {merge_base} failed in {}: {err}", worktree.display());
  }
  let conflicted = lines.filter(|line| !line.is_empty()).map(str::to_string).collect();
  Ok(Merge { tree, conflicted })
}

/// The tree of the commit `head`.
pub(super) async fn head_tree(worktree: &Path, head: &str) -> anyhow::Result<String> {
  git::git_rev_parse_optional(worktree, &format!("{head}^{{tree}}"))
    .await
    .ok_or_else(|| anyhow::anyhow!("{head} holds no tree in {}", worktree.display()))
}
