//! A task commit that is already on main needs a landed record, but no main write and no CI read.

use std::path::Path;

use super::history;
use super::record::{
  LandingRecord, QueueEnd, STATE_LANDED, STATE_LANDED_NO_CI, write_queued_record,
};
use super::shared::{LandRemote, TaskLanding, now_rfc3339};
use super::squash;
use crate::git;
use crate::land_queue::Claim;

/// A commit on main that already contains the task branch's changes, and the base before that commit.
pub(super) struct ExistingCommit {
  pub(super) sha: String,
  pub(super) base_before: String,
}

/// The commit on `base_ref` that contains `tip`, when every task commit is already there.
pub(super) async fn find(
  worktree: &Path,
  base_ref: &str,
  branch: &str,
  tip: &str,
) -> anyhow::Result<Option<ExistingCommit>> {
  if history::has_merge(worktree, base_ref).await?
    || !squash::merges_to_tree_of(worktree, base_ref, base_ref).await?
  {
    return Ok(None);
  }
  let creation = git::git_branch_creation_point(worktree, branch).await?;
  let count = git::git_rev_list_count_checked(worktree, &format!("{creation}..{tip}")).await?;
  if count == 0 {
    return Ok(None);
  }
  // Main can hold the tree of the change under no commit that matches its patches. The rebase then drops the commits as
  // empty.
  let sha = match git::git_verify_branch_landed(worktree, base_ref, branch, tip, &creation).await {
    Ok(sha) => sha,
    Err(error) => {
      tracing::info!(target: "charliebot_tasks", %error, "land_held_change_has_no_commit");
      return Ok(None);
    }
  };
  let base_before = git::git_rev_parse(worktree, &format!("{sha}^1"))
    .await
    .ok_or_else(|| anyhow::anyhow!("the landed commit {sha} has no first parent"))?;
  Ok(Some(ExistingCommit { sha, base_before }))
}

/// Record a task commit that already reached `tested_base` before this turn writes main, and close its PRs. Releases
/// the queue claim before closing the PRs so other landings do not wait behind a commit that needs no write.
#[allow(
  clippy::too_many_arguments,
  reason = "each argument is one part of the queued landing state"
)]
pub(super) async fn try_finish<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  claim: &mut Claim,
  mut waiting: LandingRecord,
  tested_base: &str,
  queued_sha: &str,
  published: &str,
  gated: bool,
  record_sha: &mut String,
) -> anyhow::Result<Option<QueueEnd>> {
  let Some(existing) = find(&ctx.worktree, tested_base, &ctx.branch_name, &waiting.sha).await?
  else {
    return Ok(None);
  };
  waiting.sha = existing.sha;
  waiting.base_before = Some(existing.base_before);
  waiting.pushed_at = Some(now_rfc3339());
  waiting.state = if gated { STATE_LANDED } else { STATE_LANDED_NO_CI }.to_string();
  if !write_queued_record(&ctx.session_dir, queued_sha, &waiting)? {
    claim.release().await?;
    return Ok(Some(QueueEnd::Superseded));
  }
  claim.release().await?;
  *record_sha = waiting.sha.clone();
  remote.close_task_prs(ctx, published, &waiting.sha).await.map_err(|error| {
    anyhow::anyhow!(
      "{published} holds {} and landing.json reads {}, but {error:#}",
      waiting.sha,
      waiting.state
    )
  })?;
  Ok(Some(QueueEnd::Record(Box::new(waiting))))
}
