//! The merges of a landing, each run by `git merge-tree`, which writes the tree of the merge in the object store: a path
//! that the merge conflicts on keeps its conflicted content there, and the merge names those paths. `squash` takes the
//! tree of the head merged onto its base. A review's landing checks a moved head against the reviewed change merged onto
//! the head's base: a clean rebase must equal that tree (`review_rebase`).

use std::path::Path;
use std::time::Duration;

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

/// Merges `reviewed` over its own merge base with `base_ref`, onto the commit `onto`.
async fn reviewed_onto(
  worktree: &Path,
  reviewed: &str,
  onto: &str,
  base_ref: &str,
) -> anyhow::Result<Merge> {
  let reviewed_base = history::merge_base(worktree, reviewed, base_ref).await?;
  merge_commits(worktree, &reviewed_base, onto, reviewed).await
}

/// Merges `theirs` into `ours` over `merge_base`.
pub(super) async fn merge_commits(
  worktree: &Path,
  merge_base: &str,
  ours: &str,
  theirs: &str,
) -> anyhow::Result<Merge> {
  let base_arg = format!("--merge-base={merge_base}");
  let action = format!("merging {theirs} onto {ours} over {merge_base}");
  merge_tree(worktree, &[&base_arg, ours, theirs], GIT_READ_TIMEOUT, &action).await
}

/// Runs `git merge-tree` on `revisions`: an optional `--merge-base`, then the two sides. The merge runs in the object
/// store, so the worktree and its index stay as they are. `action` names the merge in the error.
pub(super) async fn merge_tree(
  worktree: &Path,
  revisions: &[&str],
  limit: Duration,
  action: &str,
) -> anyhow::Result<Merge> {
  let mut args = vec!["merge-tree", "--write-tree", "--name-only", "--no-messages"];
  args.extend_from_slice(revisions);
  let (ok, out, err) = git::git_stdout(worktree, &args, limit, "git merge-tree").await;
  // The first line is the tree of the merge. A conflicting merge exits 1 and lists its conflicted paths after it, one
  // per line.
  let mut lines = out.lines();
  let tree = lines.next().unwrap_or_default().trim().to_string();
  let conflicted: Vec<String> =
    lines.map(|file| file.trim_end().to_string()).filter(|file| !file.is_empty()).collect();
  if tree.len() != 40
    || !tree.bytes().all(|byte| byte.is_ascii_hexdigit())
    || (!ok && conflicted.is_empty())
  {
    anyhow::bail!("{action} failed in {}: {err}", worktree.display());
  }
  Ok(Merge { tree, conflicted })
}

/// The tree of the commit `head`.
pub(super) async fn head_tree(worktree: &Path, head: &str) -> anyhow::Result<String> {
  git::git_rev_parse_optional(worktree, &format!("{head}^{{tree}}"))
    .await
    .ok_or_else(|| anyhow::anyhow!("{head} holds no tree in {}", worktree.display()))
}
