//! A task commit that is already on main needs a record and CI verdict, but no main write.

use std::path::Path;

use super::history;
use super::post_merge;
use super::record::{LandingRecord, QueueEnd, STATE_LANDED_NO_CI, write_queued_record};
use super::shared::{LandRemote, TaskLanding, now_rfc3339};
use super::standing;
use crate::git;
use crate::land_queue::{self, Cadence};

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
  if history::has_merge(worktree, base_ref).await? || history::has_unlanded_commits(worktree, base_ref).await? {
    return Ok(None);
  }
  let creation = git::git_branch_creation_point(worktree, branch).await?;
  let count = git::git_rev_list_count_checked(worktree, &format!("{creation}..{tip}")).await?;
  if count == 0 {
    return Ok(None);
  }
  let sha =
    git::git_verify_branch_landed(worktree, base_ref, branch, tip, &creation).await.map_err(anyhow::Error::msg)?;
  let base_before = git::git_rev_parse(worktree, &format!("{sha}^1"))
    .await
    .ok_or_else(|| anyhow::anyhow!("the landed commit {sha} has no first parent"))?;
  Ok(Some(ExistingCommit { sha, base_before }))
}

/// Record and observe a task commit that already reached `tested_base` before this turn writes main. Releases the
/// queue claim before observing CI so other landings do not wait behind a commit that needs no write.
#[allow(clippy::too_many_arguments, reason = "each argument is one part of the queued landing state")]
pub(super) async fn try_finish<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  claim: &mut land_queue::Claim,
  mut waiting: LandingRecord,
  tested_base: &str,
  queued_sha: &str,
  published: &str,
  gated: bool,
  cadence: Cadence,
  record_sha: &mut String,
) -> anyhow::Result<Option<QueueEnd>> {
  let Some(existing) = find(&ctx.worktree, tested_base, &ctx.branch_name, &waiting.sha).await? else {
    return Ok(None);
  };
  waiting.sha = existing.sha;
  waiting.base_before = Some(existing.base_before);
  waiting.pushed_at = Some(now_rfc3339());
  if !write_queued_record(&ctx.session_dir, queued_sha, &waiting)? {
    claim.release().await?;
    return Ok(Some(QueueEnd::Superseded));
  }
  claim.release().await?;
  *record_sha = waiting.sha.clone();
  let record = finish(remote, ctx, waiting, published, gated, cadence).await?;
  Ok(Some(QueueEnd::Record(Box::new(record))))
}

/// Observe a commit that was already on main when `charliebot land` ran.
async fn finish<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  waiting: LandingRecord,
  published: &str,
  gated: bool,
  cadence: Cadence,
) -> anyhow::Result<LandingRecord> {
  standing::require_main_commit(ctx, &waiting.sha).await?;
  let landed_sha = waiting.sha.clone();
  let record = if gated {
    post_merge::observe_or_error(remote, ctx, waiting, cadence).await
  } else {
    LandingRecord { state: STATE_LANDED_NO_CI.to_string(), ..waiting }
  };
  if !write_queued_record(&ctx.session_dir, &landed_sha, &record)? {
    tracing::info!(target: "charliebot_tasks", sha = %record.sha, state = %record.state, "land_existing_observed_superseded");
  }
  remote.close_task_prs(ctx, published, &record.sha).await.map_err(|error| {
    anyhow::anyhow!("{published} holds {} and landing.json reads {}, but {error:#}", record.sha, record.state)
  })?;
  Ok(record)
}
