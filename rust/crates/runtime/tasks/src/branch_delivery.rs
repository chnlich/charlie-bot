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
//! commit (one the run made, or an inherited commit of the task branch it started from that the base does not hold),
//! and the recorded commit is published (`approved_published`): on origin's task branch after a fetch, or on
//! the base once a pull request merged it and GitHub deleted the task branch. The base holds it when the commit is an
//! ancestor of the base, or a patch-equivalent of the commit or of the branch's whole change: a squash merge writes
//! that whole change as one commit. So a completed repo implement task has either a landing verified on its base, or
//! an approved commit published on its task branch or on its base. The completion evidence says which (an `approved:`
//! ref in place of a `landed:` one), and so does the report the delegator receives (`expected_outputs::assess`). Every
//! read is of git and of the record, so a server restart that replays the review run's end reaches the same answer.

use std::path::Path;
use std::time::Duration;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_core::git::{remote_ref, strip_remote_ref};
use charliebot_services::RuntimeHooks;
use charliebot_store::Store;
use charliebot_store::layout;
use charliebot_store::metadata::{SessionMetadata, read_session_metadata};
use charliebot_store::run_records::RunRecord;

use crate::delivery_mode::{self, Delivery};
use crate::git;
use crate::land::review_rebase::ReviewCheck;
use crate::land::{self, LandOptions, LandingRecord, TaskLanding};
use crate::landing_caller::ReviewStart;
use crate::review_text;
use crate::work_branch;

/// The prefix of the completion evidence ref that names an approved commit of a published task branch. The commit may
/// sit on the base instead once the pull request deleted the branch.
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
  let review_start = crate::landing_caller::refuse_land_caller(
    home,
    options.caller_run_token.as_deref(),
    Some(task_session_id),
  )?;
  let session_cgroup = SessionCgroupConfig::from_config(&registry.load_config(home)?);
  let ctx = TaskLanding::load(home, task_session_id, &session_cgroup).await?;
  publish(&ctx, home, review_start.as_ref()).await
}

/// Push the task branch of a loaded venue and record the approval. `review_start` is the start the caller's first
/// review recorded: a head that moved to another change is recorded as `review-needed` and not pushed.
pub(crate) async fn publish(
  ctx: &TaskLanding,
  home: &Path,
  review_start: Option<&ReviewStart>,
) -> anyhow::Result<LandingRecord> {
  if !ctx.worktree.is_dir() {
    anyhow::bail!("worktree {} of task {} does not exist", ctx.worktree.display(), ctx.session_id);
  }
  let (ok, changed, err) = git::git_stdout(
    &ctx.worktree,
    &["status", "--porcelain", "--untracked-files=no"],
    STATUS_TIMEOUT,
    "git status",
  )
  .await;
  anyhow::ensure!(ok, "git status failed in {}: {err}", ctx.worktree.display());
  anyhow::ensure!(
    changed.trim().is_empty(),
    "the worktree {} holds uncommitted changes to tracked files; commit or restore them before the delivery:\n{changed}",
    ctx.worktree.display()
  );
  let published = review_text::review_published_branch(&ctx.base_branch);
  land::fetch_base(&ctx.worktree, published).await?;
  land::outbound_checks(
    home,
    &ctx.worktree,
    &ctx.repo_path,
    &ctx.branch_name,
    &remote_ref(published),
    None,
  )
  .await?;
  // The branch goes to origin only at the head the review recorded or a clean rebase of its change. Any other head is
  // recorded as `review-needed` here, right before the push, and the server queues a new review of it.
  let head = land::head_sha(&ctx.worktree).await?;
  let prev = land::read_landing_record(&ctx.session_dir)?;
  let approval = match land::review_rebase::check_review_head(
    ctx,
    published,
    review_start,
    &head,
    prev.as_ref(),
    &remote_ref(published),
  )
  .await?
  {
    ReviewCheck::Moved(record) => {
      land::write_landing_record(&ctx.session_dir, &record)?;
      return Ok(*record);
    }
    ReviewCheck::Lands { approval, .. } => approval,
  };
  land::push_task_branch(ctx, &ctx.branch_name).await?;
  let record = LandingRecord {
    state: land::STATE_APPROVED_NOT_LANDED.to_string(),
    repo: ctx.repo.clone(),
    base: published.to_string(),
    sha: head,
    pr_url: None,
    checks: Vec::new(),
    head_pushed_at: Some(land::now_rfc3339()),
    pushed_at: None,
    rebase_retries: 0,
    queue_ref: None,
    base_before: None,
    fix_rounds: 0,
    prior_write: None,
    approved_sha: approval.or_else(|| prev.as_ref().and_then(|record| record.approved_sha.clone())),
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
    return Ok((
      None,
      format!("work run {} records no repo, branch, base and worktree to verify", work_run.id),
    ));
  };
  let refuse =
    |reason: String| Ok((None, format!("the task spec declares branch delivery, and {reason}")));
  let repo = Path::new(repo_path);
  let Some(tip) = git::git_rev_parse(repo, branch_name).await else {
    return refuse(format!("branch {branch_name} does not resolve in {repo_path}"));
  };
  let creation = match git::git_branch_creation_point(repo, branch_name).await {
    Ok(creation) => creation,
    Err(error) => {
      return refuse(format!(
        "the creation point of branch {branch_name} cannot be read: {error:#}"
      ));
    }
  };
  // A run that made no commit is no approval gap: its own reason is the fact to report, so it is judged first. The base
  // does not move in a branch delivery, so the inherited commits a task branch started from still count here.
  let target = review_text::review_landing_target(base_branch);
  match work_branch::delivered_commit_count(repo, branch_name, &target).await {
    Ok(0) => {
      let reason =
        work_branch::no_commit_reason(Path::new(worktree_path), branch_name, &tip, &creation)
          .await?;
      return refuse(reason);
    }
    Ok(_) => {}
    Err(error) => {
      return refuse(format!("counting the commits of branch {branch_name} failed: {error:#}"));
    }
  }
  let record = match land::read_landing_record(session_dir)? {
    Some(record) if record.state == land::STATE_APPROVED_NOT_LANDED => record,
    Some(record) => return refuse(format!("the landing record holds state {}", record.state)),
    None => {
      return refuse(
        "the task holds no approval record: the review run did not run `charliebot land`"
          .to_string(),
      );
    }
  };
  if tip != record.sha {
    return refuse(format!(
      "branch {branch_name} moved to {tip} after the review approved {}",
      record.sha
    ));
  }
  let target = remote_ref(branch_name);
  let base = review_text::review_landing_target(&record.base);
  match approved_published(repo, &target, &record.sha, &base).await {
    Ok(None) => Ok((Some((target, record.sha, repo_path.to_string())), String::new())),
    Ok(Some(base_commit)) => Ok((
      Some((target, record.sha.clone(), repo_path.to_string())),
      format!(
        "the task branch is no longer on origin, and approved commit {} is on {base} as {base_commit}",
        record.sha
      ),
    )),
    Err(reason) => {
      refuse(format!("the approved commit {} does not verify on {target}: {reason}", record.sha))
    }
  }
}

/// Whether the approved commit is published: on `branch`, origin's task branch, or else on `target`, the base as
/// `origin/<base>`. The base holds it when a commit of the task branch past its creation point reached the base by
/// ancestry or as a patch-equivalent commit, or when one base commit holds the whole change as a squash merge does.
/// That is how a squash or rebase merge of a pull request lands it after GitHub deletes the task branch. Returns
/// `None` when origin's task branch holds it, else the base commit that does.
pub(crate) async fn approved_published(
  repo: &Path,
  branch: &str,
  commit: &str,
  target: &str,
) -> Result<Option<String>, String> {
  let (on_branch, branch_reason) = git::git_verify_commit_landed(repo, branch, commit).await;
  if on_branch {
    return Ok(None);
  }
  let task_branch = strip_remote_ref(branch).unwrap_or(branch);
  let creation = git::git_branch_creation_point(repo, task_branch).await.map_err(|error| {
    format!("{branch_reason}; and the creation point of {task_branch} cannot be read: {error:#}")
  })?;
  git::git_verify_branch_landed(repo, target, task_branch, commit, &creation)
    .await
    .map(Some)
    .map_err(|base_reason| format!("{branch_reason}; and it is not on {target}: {base_reason}"))
}

/// The approval of the work run that a reviewed branch delivery's review run reviewed, read now from git and the record
/// as `approved_branch` gives it. The report states it, so a restart that replays the review's end states the same one.
pub(crate) async fn review_approval(
  store: &Store,
  meta: &SessionMetadata,
  review: &RunRecord,
) -> anyhow::Result<(Option<(String, String, String)>, String)> {
  let Some(work_run_id) = review.review_of_run_id.as_deref() else {
    anyhow::bail!("review run {} is not chained to a work run", review.id);
  };
  let runs = store.list_run_records_sync(&meta.id)?;
  let Some(work_run) = runs.iter().find(|run| run.id == work_run_id) else {
    anyhow::bail!(
      "review run {} names work run {work_run_id}, which task {} does not hold",
      review.id,
      meta.id
    );
  };
  approved_branch(work_run, &store.session_dir(&meta.id)).await
}

/// Whether the commit of a completion claim is published in `repo`, judged by the task's delivery: a landing is on its
/// base (`git_verify_commit_landed`), and an approved commit of a branch delivery is on its task branch or its base.
pub(crate) async fn claim_published(
  meta: &SessionMetadata,
  record: Option<&LandingRecord>,
  repo: &Path,
  branch: &str,
  commit: &str,
) -> (bool, String) {
  match delivery_mode::of_task(meta.task.as_ref()) {
    Delivery::Land => git::git_verify_commit_landed(repo, branch, commit).await,
    Delivery::Branch => {
      let Some(record) = record else {
        return (false, "the task has no landing record".to_string());
      };
      match approved_published(
        repo,
        branch,
        commit,
        &review_text::review_landing_target(&record.base),
      )
      .await
      {
        Ok(_) => (true, String::new()),
        Err(reason) => (false, reason),
      }
    }
  }
}

#[cfg(test)]
mod tests;
