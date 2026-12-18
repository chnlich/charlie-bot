//! The chain's final review (`STATE_FINAL_REVIEW_NEEDED`): a head that a review moved past the chain's last fix round.
//!
//! A review that repairs a blocking defect at the chain's last fix round moves the head past the record it read. The
//! chain then takes one more review of that head, which makes no commit, so a chain gets at most one such review. Only a
//! move that the reviewing run made takes it: a head whose change is not the reviewed change plus the commits the review
//! made is refused, and so is a commit that another run made.
//!
//! A rebase conflict at the last fix round takes the same step: the reviewing run makes the resolution, which is the
//! conflicted head rebased onto the base branch with only the conflicting paths changed, and the head takes the final
//! review. The resolution is accepted only when the head differs from that rebase at those paths alone
//! (`resolves_only_conflicts`). A conflict after that step ends blocked.

use std::path::Path;

use charliebot_store::metadata::UtcDateTime;

use super::history;
use super::merge_check;
use super::record::{LandingRecord, MAX_FIX_ROUNDS, STATE_REBASE_CONFLICT, STATE_REVIEW_NEEDED};
use super::shared::{GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT};
use crate::git;
use crate::landing_caller::ReviewStart;

/// Whether `prev` is the record that the last review read and that leaves no fix round: a review-needed record at
/// `MAX_FIX_ROUNDS` whose head is `reviewed`. Only a move past such a record can take the final review, and only while
/// the chain has not taken its final step.
pub(super) fn is_final_candidate(prev: Option<&LandingRecord>, reviewed: &str) -> bool {
  prev.is_some_and(|record| {
    record.state == STATE_REVIEW_NEEDED
      && record.sha == reviewed
      && record.fix_rounds == MAX_FIX_ROUNDS
      && !record.final_step_taken
  })
}

/// Whether `record` is a rebase conflict that took the chain's final step: its resolution is the
/// one move that takes the final review.
pub(super) fn is_final_conflict(record: &LandingRecord) -> bool {
  record.state == STATE_REBASE_CONFLICT && record.final_step_taken
}

/// Whether `head` is the resolution of the rebase conflict that `conflicted` met: `head` differs from the rebase of
/// `conflicted` onto the base branch's tip at the conflicting paths alone. Every path that differs must be one that the
/// rebase conflicts on, so the head holds the rebase and the resolution of those paths and no other change. A head that
/// is not rebased onto the current tip differs at the paths that the base moved, and fails.
pub(super) async fn resolves_only_conflicts(
  worktree: &Path,
  conflicted: &str,
  head: &str,
  base_ref: &str,
) -> anyhow::Result<bool> {
  let merge = merge_check::reviewed_onto_base(worktree, conflicted, base_ref).await?;
  let tree = merge_check::head_tree(worktree, head).await?;
  // `--no-renames` lists the old name of a renamed path as well as the new one. With rename detection, a rename from a
  // path outside the conflicts onto a conflicted name would show only that name, and the check would pass.
  let (listed, differing, err) = git::git_stdout(
    worktree,
    &["diff", "--name-only", "--no-renames", merge.tree.as_str(), tree.as_str()],
    GIT_READ_TIMEOUT,
    "git diff",
  )
  .await;
  anyhow::ensure!(listed, "comparing {head} with its merge in {} failed: {err}", worktree.display());
  Ok(differing.lines().all(|path| merge.conflicted.iter().any(|conflicted| conflicted == path)))
}

/// Whether `head` holds only the change that the review run `review` made. The reviewed change, merged onto the head's
/// base, is the start of a fold; each commit above that base that the review made is merged over the fold in turn. The
/// head passes when the fold's tree is the head's tree, so a change that the fold lacks, from another run or a work run,
/// fails the check.
///
/// A review-made commit is one whose author date is after the start of the review round that read `review.sha` (see
/// `ReviewStart::started_at`). The author date survives a rebase, so a commit that another run made before the start
/// stays out of the fold after the landing rebases it. The round's commits that `review.sha` holds are dated before the
/// start, so the fold does not replay them. A commit dated in the start's own second counts as earlier: the check
/// refuses in that case, never accepts a commit it cannot place.
pub(super) async fn moved_only_by_review(
  worktree: &Path,
  review: &ReviewStart,
  head: &str,
  base_ref: &str,
) -> anyhow::Result<bool> {
  let Some(started) = review.started_at else {
    anyhow::bail!("review run {} holds no start time, so its commits cannot be told from another run's", review.run_id);
  };
  let head_base = history::merge_base(worktree, head, base_ref).await?;
  let made = review_made_commits(worktree, &head_base, head, started).await?;
  if made.is_empty() {
    return Ok(false);
  }
  let reviewed = merge_check::reviewed_onto_head_base(worktree, &review.sha, head, base_ref).await?;
  if !reviewed.conflicted.is_empty() {
    return Ok(false);
  }
  let mut tree = reviewed.tree;
  for commit in &made {
    let ours = commit_of_tree(worktree, &tree).await?;
    let merge = merge_check::merge_commits(worktree, &commit.parent, &ours, &commit.sha).await?;
    if !merge.conflicted.is_empty() {
      return Ok(false);
    }
    tree = merge.tree;
  }
  Ok(tree == merge_check::head_tree(worktree, head).await?)
}

/// A first-parent commit above a base that the review run made, with its first parent.
struct MadeCommit {
  sha: String,
  parent: String,
}

/// The first-parent commits of `base..head` that the review run made, oldest first: those whose author date is after
/// `started`.
async fn review_made_commits(
  worktree: &Path,
  base: &str,
  head: &str,
  started: UtcDateTime,
) -> anyhow::Result<Vec<MadeCommit>> {
  let range = format!("{base}..{head}");
  let (listed, out, err) = git::git_stdout(
    worktree,
    &["log", "--first-parent", "--reverse", "--format=%H %at %P", range.as_str()],
    GIT_READ_TIMEOUT,
    "git log",
  )
  .await;
  anyhow::ensure!(listed, "listing the commits of {range} in {} failed: {err}", worktree.display());
  let started_secs = started.into_inner().unix_timestamp();
  let mut made = Vec::new();
  for line in out.lines() {
    let mut fields = line.split_whitespace();
    let (Some(sha), Some(stamp), Some(parent)) = (fields.next(), fields.next(), fields.next()) else {
      anyhow::bail!("commit {line} of {range} has no parent in {}", worktree.display());
    };
    if stamp.parse::<i64>()? > started_secs {
      made.push(MadeCommit { sha: sha.to_string(), parent: parent.to_string() });
    }
  }
  Ok(made)
}

/// A commit that holds `tree`, which `merge-tree` needs as its operand. Nothing refers to it, and the commit is left to
/// the object store's garbage collection, as the squash commit is.
async fn commit_of_tree(worktree: &Path, tree: &str) -> anyhow::Result<String> {
  let (ok, sha, err) =
    git::git_stdout(worktree, &["commit-tree", tree, "-m", "review fold"], GIT_WRITE_TIMEOUT, "git commit-tree").await;
  anyhow::ensure!(ok, "writing a commit of tree {tree} failed in {}: {err}", worktree.display());
  Ok(sha.trim().to_string())
}
