//! The delivery of a task whose spec declares `branch` (`delivery_mode`): the reviewed task branch goes to origin and
//! the base branch does not move.
//!
//! `deliver` is the entry behind `charliebot land`. For a task that lands it runs the landing (`land::land`). For a
//! branch delivery it runs the landing's caller check and outbound checks, pushes the task branch, and records
//! `approved-not-landed` with the pushed commit in the session's `landing.json`. Only the task's review run reaches
//! this call (`landing_caller`), so the record is the review's approval of exactly that commit.
//!
//! `approved_branch` is the completion side. A branch delivery completes its task only while all of these hold: the
//! record's state is `approved-not-landed`, the task branch still points at the recorded commit, the branch delivers a
//! commit (one past its creation point, or an inherited commit of the task branch it started from that the base does
//! not hold), and origin's task branch holds the recorded commit after a fetch. So a completed
//! repo implement task has either a landing verified on its base, or an approved commit verified on its published
//! task branch. The completion evidence says which (an `approved:` ref in place of a `landed:` one), and so does the
//! report the delegator receives (`expected_outputs::assess`). Every read is of git and of the record, so a server
//! restart that replays the review run's end reaches the same answer.

use std::path::Path;
use std::time::Duration;

use charliebot_core::git::remote_ref;
use charliebot_services::RuntimeHooks;
use charliebot_store::layout;
use charliebot_store::metadata::read_session_metadata;
use charliebot_store::run_records::RunRecord;

use crate::delivery_mode::{self, Delivery};
use crate::git;
use crate::land::{self, LandOptions, LandingRecord, TaskLanding};
use crate::review_text;
use crate::work_branch;

/// The prefix of the completion evidence ref that names an approved commit on a published task branch.
pub const APPROVED_REF_PREFIX: &str = "approved:";

const STATUS_TIMEOUT: Duration = Duration::from_secs(30);

/// Deliver the task of `task_session_id`: land it on its base, or, when its spec declares `branch`, publish its
/// reviewed branch and record the approval. The base branch is never written on the second path.
pub async fn deliver(
  registry: &RuntimeHooks,
  home: &Path,
  task_session_id: &str,
  options: &LandOptions,
) -> anyhow::Result<LandingRecord> {
  let session_dir = charliebot_core::config::sessions_dir_in(home).join(task_session_id);
  let meta_path = layout::metadata_path(&session_dir);
  // A session that does not read is the landing's refusal to word, so it takes the landing path.
  let meta = read_session_metadata(&meta_path).ok().flatten();
  if delivery_mode::of_task(meta.as_ref().and_then(|meta| meta.task.as_ref())) != Delivery::Branch {
    return land::land(registry, home, task_session_id, options).await;
  }
  options.validate()?;
  crate::landing_caller::refuse_caller(home, options.caller_run_token.as_deref(), Some(task_session_id))?;
  let ctx = TaskLanding::load(home, task_session_id).await?;
  publish(&ctx, home).await
}

/// Push the task branch of a loaded venue and record the approval.
pub(crate) async fn publish(ctx: &TaskLanding, home: &Path) -> anyhow::Result<LandingRecord> {
  if !ctx.worktree.is_dir() {
    anyhow::bail!("worktree {} of task {} does not exist", ctx.worktree.display(), ctx.session_id);
  }
  let (ok, changed, err) =
    git::git_stdout(&ctx.worktree, &["status", "--porcelain", "--untracked-files=no"], STATUS_TIMEOUT, "git status")
      .await;
  anyhow::ensure!(ok, "git status failed in {}: {err}", ctx.worktree.display());
  anyhow::ensure!(
    changed.trim().is_empty(),
    "the worktree {} holds uncommitted changes to tracked files; commit or restore them before the delivery:\n{changed}",
    ctx.worktree.display()
  );
  let published = review_text::review_published_branch(&ctx.base_branch);
  land::fetch_base(&ctx.worktree, published).await?;
  land::outbound_checks(home, &ctx.worktree, &ctx.repo_path, &ctx.branch_name, &remote_ref(published), None).await?;
  land::push_task_branch(ctx, &ctx.branch_name).await?;
  let record = LandingRecord {
    state: land::STATE_APPROVED_NOT_LANDED.to_string(),
    repo: ctx.repo.clone(),
    base: published.to_string(),
    sha: land::head_sha(&ctx.worktree).await?,
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: Some(land::now_rfc3339()),
    ci_passed_at: None,
    pushed_at: None,
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    prior_write: None,
    new_failures: None,
    screenshot_check: None,
    error: None,
  };
  land::write_landing_record(&ctx.session_dir, &record)?;
  Ok(record)
}

/// The approved commit a branch delivery completes with, as `(published task branch, commit, repo path)`, or the
/// reason it completes with none.
pub(crate) async fn approved_branch(
  work_run: &RunRecord,
  session_dir: &Path,
) -> anyhow::Result<(Option<(String, String, String)>, String)> {
  let (Some(repo_path), Some(branch_name), Some(base_branch), Some(worktree_path)) = (
    work_run.repo_path.as_deref(),
    work_run.branch_name.as_deref(),
    work_run.base_branch.as_deref(),
    work_run.worktree_path.as_deref(),
  ) else {
    return Ok((None, format!("work run {} records no repo, branch, base and worktree to verify", work_run.id)));
  };
  let refuse = |reason: String| Ok((None, format!("the task spec declares branch delivery, and {reason}")));
  let repo = Path::new(repo_path);
  let Some(tip) = git::git_rev_parse(repo, branch_name).await else {
    return refuse(format!("branch {branch_name} does not resolve in {repo_path}"));
  };
  let creation = match git::git_branch_creation_point(repo, branch_name).await {
    Ok(creation) => creation,
    Err(error) => return refuse(format!("the creation point of branch {branch_name} cannot be read: {error:#}")),
  };
  // A run that made no commit is no approval gap: its own reason is the fact to report, so it is judged first. The base
  // does not move in a branch delivery, so the inherited commits a task branch started from still count here.
  let target = review_text::review_landing_target(base_branch);
  match work_branch::delivered_commit_count(repo, branch_name, &target, &creation).await {
    Ok(0) => {
      let reason = work_branch::no_commit_reason(Path::new(worktree_path), branch_name, &tip, &creation).await?;
      return refuse(reason);
    }
    Ok(_) => {}
    Err(error) => return refuse(format!("counting the commits of branch {branch_name} failed: {error:#}")),
  }
  let record = match land::read_landing_record(session_dir)? {
    Some(record) if record.state == land::STATE_APPROVED_NOT_LANDED => record,
    Some(record) => return refuse(format!("the landing record holds state {}", record.state)),
    None => {
      return refuse("the task holds no approval record: the review run did not run `charliebot land`".to_string());
    }
  };
  if tip != record.sha {
    return refuse(format!("branch {branch_name} moved to {tip} after the review approved {}", record.sha));
  }
  let target = remote_ref(branch_name);
  let (published, reason) = git::git_verify_commit_landed(repo, &target, &record.sha).await;
  if !published {
    return refuse(format!("the approved commit {} does not verify on {target}: {reason}", record.sha));
  }
  Ok((Some((target, record.sha, repo_path.to_string())), String::new()))
}

#[cfg(test)]
mod tests;
