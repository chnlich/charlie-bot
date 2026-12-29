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
//! round's head holds after the queue rewrote it. Any other moved head is not landed or delivered while the chain has
//! a fix round left: the check returns a `review-needed` record that names the head, and the caller writes it. The
//! server then queues a new independent review of that head (`execution::review_spawn`). A moved head that would open
//! a round past `MAX_FIX_ROUNDS` lands as usual instead: the limit bounds the reviews a chain queues, not the commit
//! the last review leaves, and the landing says that it was not reviewed (`notice`). A head that resolved a rebase
//! conflict always gets its review: it answers the conflict round, so it opens no fix round.
//!
//! A review that ends without a landing call can leave such a head too. The end of its run applies the same check
//! (`record_head_left_by_review`) and records `review-needed`; past `MAX_FIX_ROUNDS` it records nothing.

use std::path::Path;

use anyhow::Context as _;
use charliebot_core::git::remote_ref;
use charliebot_store::run_records::RunRecord;

use super::merge_check;
use super::record::{
  Chain, LandingRecord, MAX_FIX_ROUNDS, STATE_REBASE_CONFLICT, STATE_REVIEW_NEEDED, STATE_WAITING,
  chain_after, names_landed_commit, opens_round, read_landing_record, write_landing_record,
};
use super::shared::{GIT_READ_TIMEOUT, TaskLanding};
use crate::git;
use crate::landing_caller::ReviewStart;
use crate::{review_text, work_branch};

/// What the review-start check decides for a landing head.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReviewCheck {
  /// The head lands. `approval` is the review start that the head matched when it is the caller's own start: the
  /// landing records it as the chain's approved change. `None` keeps the approved change the chain already holds, and
  /// also covers a call that no review makes. `unreviewed` is the notice of a head that lands past the last fix round
  /// with a change no review read.
  Lands { approval: Option<String>, unreviewed: Option<String> },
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
    return Ok(ReviewCheck::Lands { approval: None, unreviewed: None });
  };
  if review.sha == head || rebase_keeps_changes(&ctx.worktree, &review.sha, head, base_ref).await? {
    return Ok(ReviewCheck::Lands { approval: Some(review.sha.clone()), unreviewed: None });
  }
  let approved = prev.and_then(|record| record.approved_sha.as_deref());
  if let Some(approved) = approved
    && (approved == head || rebase_keeps_changes(&ctx.worktree, approved, head, base_ref).await?)
  {
    return Ok(ReviewCheck::Lands { approval: None, unreviewed: None });
  }
  let Some(moved) = moved_head(prev, head, &review.sha)? else {
    let reviewed = [Some(review.sha.as_str()), approved].into_iter().flatten();
    let unreviewed = unreviewed_notice(&ctx.worktree, reviewed, head, base_ref).await?;
    return Ok(ReviewCheck::Lands { approval: None, unreviewed: Some(unreviewed) });
  };
  let error = format!(
    "the task branch head is {head}, and its change differs from the change that the review of {} read, so nothing was \
     landed. The server queues a new independent review of this head: leave the branch where it is and end the run.",
    review.sha
  );
  let repo = ctx.repo.clone();
  Ok(ReviewCheck::Moved(Box::new(review_needed(repo, published, head, prev, moved, error))))
}

/// The `review-needed` record of the moved head `head`.
fn review_needed(
  repo: String,
  published: &str,
  head: &str,
  prev: Option<&LandingRecord>,
  moved: Chain,
  error: String,
) -> LandingRecord {
  LandingRecord {
    state: STATE_REVIEW_NEEDED.to_string(),
    repo,
    base: published.to_string(),
    sha: head.to_string(),
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: None,
    pushed_at: None,
    rebase_retries: prev.map_or(0, |record| record.rebase_retries),
    queue_ref: None,
    base_before: None,
    fix_rounds: moved.fix_rounds,
    conflict_rounds: moved.conflict_rounds,
    prior_write: moved.prior_write,
    approved_sha: prev.and_then(|record| record.approved_sha.clone()),
    new_failures: None,
    screenshot_check: None,
    error: Some(error),
  }
}

/// The end check of a repo review run that delivered nothing: when the run left the task branch of `work_run` at a change
/// that neither its start nor the chain's approved change holds, and no review is pending for that head, writes the
/// `review-needed` record that names it. Returns whether the record was written. It writes none once the chain's fix
/// rounds are used up, so the caller reports the run as blocked.
pub(crate) async fn record_head_left_by_review(
  work_run: &RunRecord,
  run: &RunRecord,
  session_dir: &Path,
) -> anyhow::Result<bool> {
  let (Some(repo_path), Some(branch), Some(base), Some(worktree), Some(start)) = (
    work_run.repo_path.as_deref(),
    work_run.branch_name.as_deref(),
    work_run.base_branch.as_deref(),
    work_run.worktree_path.as_deref().map(Path::new).filter(|path| path.is_dir()),
    run.review_start_sha.as_deref(),
  ) else {
    return Ok(false);
  };
  if run.work_commits == Some(0) {
    return Ok(false);
  }
  let repo_path = Path::new(repo_path);
  let Some(head) = git::git_rev_parse(repo_path, branch).await else {
    return Ok(false);
  };
  if head == start {
    return Ok(false);
  }
  let prev = read_landing_record(session_dir)?;
  if prev.as_ref().is_some_and(|record| {
    record.state == STATE_WAITING
      || names_landed_commit(record)
      || (record.state == STATE_REVIEW_NEEDED && record.sha == head)
      || (record.fix_rounds >= MAX_FIX_ROUNDS && record.state != STATE_REBASE_CONFLICT)
  }) {
    return Ok(false);
  }
  let target = review_text::review_landing_target(base);
  if work_branch::delivered_commit_count(repo_path, branch, &target).await? == 0 {
    return Ok(false);
  }
  let published = review_text::review_published_branch(base);
  let remote = remote_ref(published);
  let base_ref = match git::git_rev_parse(worktree, &remote).await {
    Some(_) => remote.as_str(),
    None => published,
  };
  let approved = prev.as_ref().and_then(|record| record.approved_sha.as_deref());
  for reviewed in [Some(start), approved].into_iter().flatten() {
    if reviewed == head || rebase_keeps_changes(worktree, reviewed, &head, base_ref).await? {
      return Ok(false);
    }
  }
  let Some(moved) = moved_head(prev.as_ref(), &head, start)? else {
    return Ok(false);
  };
  let repo = match &prev {
    Some(record) => record.repo.clone(),
    // An origin that names no `owner/name` leaves the repository path as the record's name.
    None => git::origin_repo_info(repo_path)
      .await
      .map_or_else(|_| repo_path.display().to_string(), |(repo, _)| repo),
  };
  let error = format!(
    "review run {} left the task branch head at {head}, and its change differs from the change that the review of \
     {start} read, and the run delivered nothing. The server queues a new independent review of this head.",
    run.id
  );
  let record = review_needed(repo, published, &head, prev.as_ref(), moved, error);
  write_landing_record(session_dir, &record)?;
  tracing::info!(target: "charliebot_tasks", run_id = %run.id, %head, "review_left_unreviewed_head");
  Ok(true)
}

/// The chain facts that the `review-needed` record of a moved head `head` carries, or `None` when the chain's fix rounds
/// are used up and the head lands as usual. A moved head that answers a conflict or a write of the chain adds no fix
/// round, since a round is already open. A repeat call on the head that the record already holds adds none either,
/// whatever state holds the head: the round that record opened is still the one counted. In a chain with a conflict
/// round, a head on top of a recorded head that no review has started from (`review_sha` is another) adds none, so a
/// resolved conflict never lands without its review. Any other moved head opens one, and the record is `review-needed`.
pub(super) fn moved_head(
  prev: Option<&LandingRecord>,
  head: &str,
  review_sha: &str,
) -> anyhow::Result<Option<Chain>> {
  let chain = chain_after(prev)?;
  let open = prev.is_some_and(|record| {
    opens_round(record)
      || record.sha == head
      || (record.state == STATE_REVIEW_NEEDED
        && record.conflict_rounds > 0
        && record.sha != review_sha)
  });
  let fix_rounds = chain.fix_rounds + i64::from(!open);
  Ok((fix_rounds <= MAX_FIX_ROUNDS).then_some(Chain { fix_rounds, ..chain }))
}

/// The files that the notice of an unreviewed head names before it only counts the rest.
const NAMED_FILES: usize = 5;

/// The start of the notice of an unreviewed head. A report finds the notice in a conclusion by it (`report_excerpt`).
pub(crate) const UNREVIEWED_PREFIX: &str = "landed without a review: ";

/// `landed without a review: <files, lines>`: what `head` changes beyond the clean rebase of a change that a review
/// read. Of `reviewed`, the one closest to `head` counts: the approved change can be newer than the review's start, or
/// older. Where a rebase conflicts, the merged tree holds conflict markers, and their lines count too.
async fn unreviewed_notice<'a>(
  worktree: &Path,
  reviewed: impl Iterator<Item = &'a str>,
  head: &str,
  base_ref: &str,
) -> anyhow::Result<String> {
  let mut closest: Option<(u64, Vec<String>)> = None;
  for change in reviewed {
    let merge = merge_check::reviewed_onto_head_base(worktree, change, head, base_ref).await?;
    let args = ["diff", "--numstat", "--no-renames", merge.tree.as_str(), head];
    let (ok, out, err) =
      git::git_stdout(worktree, &args, GIT_READ_TIMEOUT, "git diff --numstat").await;
    anyhow::ensure!(ok, "git diff --numstat of {head} failed in {}: {err}", worktree.display());
    let mut lines = 0;
    let mut files = Vec::new();
    for row in out.lines() {
      let mut fields = row.splitn(3, '\t');
      let (Some(added), Some(removed), Some(path)) = (fields.next(), fields.next(), fields.next())
      else {
        anyhow::bail!("git diff --numstat printed the row {row:?}");
      };
      // A binary file's counts read `-`.
      lines += added.parse::<u64>().unwrap_or(0) + removed.parse::<u64>().unwrap_or(0);
      files.push(format!("{path} (+{added} -{removed})"));
    }
    if closest.as_ref().is_none_or(|(fewest, _)| lines < *fewest) {
      closest = Some((lines, files));
    }
  }
  let (_, mut files) = closest.context("no reviewed change to compare the head with")?;
  if files.len() > NAMED_FILES {
    let rest = files.len() - NAMED_FILES;
    files.truncate(NAMED_FILES);
    files.push(format!("and {rest} more files"));
  }
  Ok(format!("{UNREVIEWED_PREFIX}{}", files.join(", ")))
}

/// Whether `head`'s tree is the clean rebase of the change that `reviewed` holds onto `head`'s base. The change is
/// `reviewed` merged over its own merge base with `base_ref`, so a main that moved elsewhere leaves it as it was. A merge
/// that conflicts has no clean rebase to equal.
async fn rebase_keeps_changes(
  worktree: &Path,
  reviewed: &str,
  head: &str,
  base_ref: &str,
) -> anyhow::Result<bool> {
  let merge = merge_check::reviewed_onto_head_base(worktree, reviewed, head, base_ref).await?;
  if !merge.conflicted.is_empty() {
    return Ok(false);
  }
  Ok(merge_check::head_tree(worktree, head).await? == merge.tree)
}
