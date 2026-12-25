//! Whether main still holds what a landing wrote: the head's change is held, or main has reverted the write and the
//! rebase replays it.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Context as _;
use regex::Regex;

use super::record::LandingRecord;
use super::shared::{GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT};
use super::{history, merge_check, squash};
use crate::git;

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

/// Whether main undid the write of `record`: a commit of `base_ref` past the written one reverts it
/// (`reverting_commit`), and applying the write (`base_before` to `sha`) to the base changes its tree. An ordinary later
/// edit of the same lines is no revert. A commit that main never held is not reverted: `standing` settles it.
///
/// Applying a reverted write again can conflict with later edits of main. That refuses the landing, unless HEAD already
/// holds the revert, since the branch's own commits then answer it.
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
  let Some(revert) = reverting_commit(worktree, base_ref, before, &record.sha).await? else {
    return Ok(false);
  };
  let merge_base = format!("--merge-base={before}");
  let merge = merge_check::merge_tree(
    worktree,
    &[&merge_base, base_ref, &record.sha],
    GIT_WRITE_TIMEOUT,
    "applying the written change to the base",
  )
  .await?;
  if !merge.conflicted.is_empty() {
    if history::is_ancestor(worktree, &revert, "HEAD").await? {
      return Ok(true);
    }
    anyhow::bail!(
      "landing refused: {revert} reverted the written commit {sha}, and applying {sha} to {base_ref} again conflicts \
       in {files}; rebase the branch onto {base_ref}, make the change again, commit it and land",
      sha = record.sha,
      files = merge.conflicted.join(", ")
    );
  }
  Ok(merge.tree != merge_check::head_tree(worktree, base_ref).await?)
}

/// A commit message's claim to revert a commit, as `git revert` writes it (`This reverts commit <sha>`) or a person does
/// (`Reverts <sha>`, `revert <sha>`). `reverted by <sha>` names the commit that reverts, so it does not match.
static REVERT_CLAIM: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"(?i)\brevert(?:s|ing)?(?:\s+commit)?[\s`]+([0-9a-f]{7,40})\b")
    .expect("the revert pattern compiles")
});

/// The newest commit in `written..base_ref` that reverts `written`: its message names it, or its patch is the exact
/// inverse of the write (`before` to `written`). A revert that a later commit's message reverts in turn does not count.
async fn reverting_commit(
  worktree: &Path,
  base_ref: &str,
  before: &str,
  written: &str,
) -> anyhow::Result<Option<String>> {
  let range = format!("{written}..{base_ref}");
  let messages = read(worktree, &["log", "--topo-order", "--format=%H%x00%B%x00", &range]).await?;
  let inverses = inverse_commits(worktree, &range, before, written).await?;
  let mut claims: Vec<String> = Vec::new();
  let mut fields = messages.split('\0');
  while let (Some(sha), Some(message)) = (fields.next(), fields.next()) {
    let sha = sha.trim();
    if claims.iter().any(|claim| sha.starts_with(claim.as_str())) {
      continue;
    }
    let named: Vec<String> =
      REVERT_CLAIM.captures_iter(message).map(|claim| claim[1].to_ascii_lowercase()).collect();
    if inverses.contains(sha) || named.iter().any(|claim| written.starts_with(claim.as_str())) {
      return Ok(Some(sha.to_string()));
    }
    claims.extend(named);
  }
  Ok(None)
}

/// The diff options under which two patches compare: no context, and binary content in full.
const PATCH_ARGS: [&str; 5] =
  ["--unified=0", "--no-renames", "--binary", "--no-ext-diff", "--no-textconv"];

/// The commits of `range` whose whole patch undoes the change from `before` to `written`.
async fn inverse_commits(
  worktree: &Path,
  range: &str,
  before: &str,
  written: &str,
) -> anyhow::Result<HashSet<String>> {
  let changed =
    read(worktree, &["diff", "--name-only", "--no-renames", "-z", before, written]).await?;
  let paths: Vec<&str> = changed.split('\0').filter(|path| !path.trim().is_empty()).collect();
  if paths.is_empty() {
    return Ok(HashSet::new());
  }
  let mut args = vec!["diff"];
  args.extend(PATCH_ARGS);
  args.extend([written, before]);
  let inverse = patch_lines(&read(worktree, &args).await?);
  // Only a commit that touches a written path can undo the write; `--full-diff` then prints its whole patch.
  let mut args = vec!["log", "-p", "--full-diff", "--format=%x00%H%x00"];
  args.extend(PATCH_ARGS);
  args.extend([range, "--"]);
  args.extend(paths);
  let log = read(worktree, &args).await?;
  let mut found = HashSet::new();
  let mut fields = log.split('\0').skip(1);
  while let (Some(sha), Some(patch)) = (fields.next(), fields.next()) {
    if patch_lines(patch) == inverse {
      found.insert(sha.to_string());
    }
  }
  Ok(found)
}

/// The lines of a patch without the blob ids and hunk positions, which move with edits elsewhere in a file. The files
/// are sorted by their header, so the order of the diff does not matter.
fn patch_lines(patch: &str) -> Vec<String> {
  let mut files: Vec<String> = Vec::new();
  for line in patch.lines() {
    if line.starts_with("diff --git ") {
      files.push(line.to_string());
    } else if let Some(file) = files.last_mut()
      && !(line.is_empty() || line.starts_with("index ") || line.starts_with("@@"))
    {
      file.push('\n');
      file.push_str(line);
    }
  }
  files.sort();
  files
}

async fn read(worktree: &Path, args: &[&str]) -> anyhow::Result<String> {
  let (ok, out, err) = git::git_stdout(worktree, args, GIT_READ_TIMEOUT, "git revert search").await;
  anyhow::ensure!(ok, "git {} failed in {}: {err}", args[0], worktree.display());
  Ok(out)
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

#[cfg(test)]
mod tests {
  use super::REVERT_CLAIM;

  /// The revert wordings of main's own commits, and a re-land's note that names the reverting commit.
  #[test]
  fn a_message_claims_the_commit_it_reverts_and_not_the_one_that_reverted() {
    let claimed = |message: &str| {
      REVERT_CLAIM.captures(message).map(|claim| claim[1].to_string()).unwrap_or_default()
    };
    for message in [
      "This reverts commit 229c24deae, reversing",
      "Reverts 229c24deae (PR #1).",
      "fix(review): revert 229c24deae so main is green",
      "How: `git revert 229c24deae` on main",
    ] {
      assert_eq!(claimed(message), "229c24deae", "{message}");
    }
    assert_eq!(claimed("This re-lands 860d313e18 (reverted by 1b17fc7472)"), "");
  }
}
