//! The review-start check of a repo review run's landing, and of its branch delivery.
//!
//! A repo review run lands the head its review recorded as its start. A head that moved after that review lands too
//! when its tree is the clean rebase of the reviewed change: `git merge-tree` merges the reviewed change onto the
//! head's base, and the head's tree must equal that merge. The check holds whichever run rebased or amended the head.
//! A resolved conflict, a moved line or a whitespace change makes the trees differ, so each needs a new review.
//!
//! The change that the chain's latest approving landing approved (`LandingRecord::approved_sha`) is a second reference:
//! the head lands when it is that change or its clean rebase, whichever review started it. A later review of a chain
//! starts at the first attempt's sha, so the approved change is the only reference that still names the change a fix
//! round's head holds after the queue rewrote it. Any other moved head is not landed or delivered: the check returns a
//! `review-needed` record that names the head, and the caller writes it. The server then queues a new independent
//! review of that head (`execution::review_spawn`).

use std::path::Path;

use super::history;
use super::record::{LandingRecord, MAX_FIX_ROUNDS, STATE_REBASE_CONFLICT, STATE_REVIEW_NEEDED, chain_after};
use super::shared::{GIT_READ_TIMEOUT, TaskLanding};
use crate::git;
use crate::landing_caller::ReviewStart;

/// What the review-start check decides for a landing head.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReviewCheck {
  /// The head lands. `approval` is the review start that the head matched when it is the caller's own start: the
  /// landing records it as the chain's approved change. `None` keeps the approved change the chain already holds, and
  /// also covers a call that no review makes.
  Lands { approval: Option<String> },
  /// The head holds a change that no review of the chain read. The caller writes this `review-needed` record and
  /// returns it, and nothing reaches the base or the task branch's origin.
  Moved(Box<LandingRecord>),
}

/// The review-start check for `head`, against the caller's review start and the chain's approved change in `prev`.
pub(crate) async fn check_review_head(
  ctx: &TaskLanding,
  published: &str,
  review: Option<&ReviewStart>,
  head: &str,
  prev: Option<&LandingRecord>,
  base_ref: &str,
) -> anyhow::Result<ReviewCheck> {
  let Some(review) = review else {
    return Ok(ReviewCheck::Lands { approval: None });
  };
  if review.sha == head || rebase_keeps_changes(&ctx.worktree, &review.sha, head, base_ref).await? {
    return Ok(ReviewCheck::Lands { approval: Some(review.sha.clone()) });
  }
  if let Some(approved) = prev.and_then(|record| record.approved_sha.as_deref())
    && (approved == head || rebase_keeps_changes(&ctx.worktree, approved, head, base_ref).await?)
  {
    return Ok(ReviewCheck::Lands { approval: None });
  }
  let (fix_rounds, prior_write) = move_rounds(prev, head, &review.sha)?;
  Ok(ReviewCheck::Moved(Box::new(LandingRecord {
    state: STATE_REVIEW_NEEDED.to_string(),
    repo: ctx.repo.clone(),
    base: published.to_string(),
    sha: head.to_string(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    ci_passed_at: None,
    pushed_at: None,
    rebase_retries: prev.map_or(0, |record| record.rebase_retries),
    queue_ref: None,
    base_before: None,
    fix_rounds,
    prior_write,
    approved_sha: prev.and_then(|record| record.approved_sha.clone()),
    new_failures: None,
    screenshot_check: None,
    error: Some(format!(
      "the task branch head is {head}, and its change differs from the change that the review of {} read, so nothing \
       was landed. The server queues a new independent review of this head: leave the branch where it is and end the run.",
      review.sha
    )),
  })))
}

/// The fix rounds of a `review-needed` record for `head`, and the chain's prior write. A moved head that answers a
/// conflict or a write of the chain adds no round, since that round is already open. A repeat call on the head that the
/// record already holds adds none either, whatever state holds the head: the round that record opened is still the one
/// counted. Any other moved head opens one. Past `MAX_FIX_ROUNDS` the review is refused, and the task ends blocked.
/// `reviewed` is the last reviewed head, which the refusal names.
pub(super) fn move_rounds(
  prev: Option<&LandingRecord>,
  head: &str,
  reviewed: &str,
) -> anyhow::Result<(i64, Option<String>)> {
  let (rounds, prior_write) = chain_after(prev)?;
  let opened = prev.is_some_and(|record| record.pushed_at.is_some() || record.state == STATE_REBASE_CONFLICT);
  let repeated = prev.is_some_and(|record| record.sha == head);
  let rounds = rounds + i64::from(!(opened || repeated));
  anyhow::ensure!(
    rounds <= MAX_FIX_ROUNDS,
    "the head moved past the last reviewed head {reviewed}, and the chain's {MAX_FIX_ROUNDS} fix rounds are used up; \
     the next review is refused and the task ends blocked"
  );
  Ok((rounds, prior_write))
}

/// Whether `head`'s tree is the clean rebase of the change that `reviewed` holds onto `head`'s base. The change is
/// `reviewed` merged over its own merge base with `base_ref`, so a main that moved elsewhere leaves it as it was.
async fn rebase_keeps_changes(worktree: &Path, reviewed: &str, head: &str, base_ref: &str) -> anyhow::Result<bool> {
  let reviewed_base = history::merge_base(worktree, reviewed, base_ref).await?;
  let head_base = history::merge_base(worktree, head, base_ref).await?;
  let Some(merged) = merged_tree(worktree, &reviewed_base, &head_base, reviewed).await? else {
    return Ok(false);
  };
  let Some(head_tree) = git::git_rev_parse_optional(worktree, &format!("{head}^{{tree}}")).await else {
    anyhow::bail!("{head} holds no tree in {}", worktree.display());
  };
  Ok(head_tree == merged)
}

/// The tree that `git merge-tree` gives for `theirs` merged onto `ours` over `merge_base`, or `None` when that merge
/// conflicts. The merge runs in the object store, so the worktree and its index stay as they are.
async fn merged_tree(worktree: &Path, merge_base: &str, ours: &str, theirs: &str) -> anyhow::Result<Option<String>> {
  let base_arg = format!("--merge-base={merge_base}");
  let (clean, out, err) = git::git_stdout(
    worktree,
    &["merge-tree", "--write-tree", "--no-messages", base_arg.as_str(), ours, theirs],
    GIT_READ_TIMEOUT,
    "git merge-tree",
  )
  .await;
  // The first line is the tree of the merge, with or without conflicts; a conflict exits 1 and lists its files after it.
  let tree = out.lines().next().unwrap_or_default().trim().to_string();
  if tree.len() != 40 || !tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
    anyhow::bail!("merging {theirs} onto {ours} failed in {}: {err}", worktree.display());
  }
  Ok(clean.then_some(tree))
}
