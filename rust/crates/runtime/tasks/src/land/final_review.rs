//! The chain's final review (`STATE_FINAL_REVIEW_NEEDED`): a head that a review moved past the chain's last fix round.
//!
//! A review that repairs a blocking defect at the chain's last fix round moves the head past the record it read. The
//! chain then takes one more review of that head, which makes no commit, so a chain gets at most one such review. Only a
//! move that the reviewing run made takes it: a commit that another run made before the review started is refused.
//!
//! A rebase conflict at the last fix round takes the same step: the reviewing run resolves the conflicting paths, and the
//! head takes the final review. The resolution is accepted only when the head differs from the reviewed change's clean
//! merge at those paths alone (`resolves_only_conflicts`). A conflict after that step ends blocked.

use std::path::Path;

use charliebot_core::git::ancestry_args;

use super::merge_check;
use super::record::{LandingRecord, MAX_FIX_ROUNDS, STATE_REBASE_CONFLICT, STATE_REVIEW_NEEDED};
use super::shared::GIT_READ_TIMEOUT;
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

/// Whether `prev` is a rebase conflict that took the chain's final step: its resolution is the one move that takes the
/// final review.
pub(super) fn is_final_conflict(prev: Option<&LandingRecord>) -> bool {
  prev.is_some_and(|record| record.state == STATE_REBASE_CONFLICT && record.final_step_taken)
}

/// Whether `head` differs from the clean merge of `reviewed` onto its base at the conflicting paths alone. Every path
/// that differs must be one that the merge conflicts on, so the head holds the rebase and the resolution of those paths
/// and no other change.
pub(super) async fn resolves_only_conflicts(
  worktree: &Path,
  reviewed: &str,
  head: &str,
  base_ref: &str,
) -> anyhow::Result<bool> {
  let merge = merge_check::reviewed_onto_head_base(worktree, reviewed, head, base_ref).await?;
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

/// Whether `head` holds only commits that the review run `review` made. `head` must descend from the reviewed head, and
/// each commit above it must be dated after the review run started. A commit that another run made before that start
/// is dated earlier, so it fails the check. A commit dated in the start's own second counts as earlier: the check refuses
/// in that case, never accepts a commit that it cannot place.
pub(super) async fn moved_only_by_review(worktree: &Path, review: &ReviewStart, head: &str) -> anyhow::Result<bool> {
  let Some(started) = review.started_at else {
    anyhow::bail!("review run {} holds no start time, so its commits cannot be told from another run's", review.run_id);
  };
  let (descends, _, _) =
    git::git_stdout(worktree, &ancestry_args(review.sha.as_str(), head), GIT_READ_TIMEOUT, "git merge-base").await;
  if !descends {
    return Ok(false);
  }
  let range = format!("{}..{head}", review.sha);
  let (listed, out, err) =
    git::git_stdout(worktree, &["log", "--format=%ct", range.as_str()], GIT_READ_TIMEOUT, "git log").await;
  anyhow::ensure!(listed, "listing the commits of {range} in {} failed: {err}", worktree.display());
  let stamps = out.lines().map(|line| line.trim().parse::<i64>()).collect::<Result<Vec<_>, _>>()?;
  let started_secs = started.into_inner().unix_timestamp();
  Ok(!stamps.is_empty() && stamps.iter().all(|stamp| *stamp > started_secs))
}
