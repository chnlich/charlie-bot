//! The landing a work run delivers: the commit the delivery check verifies on the base's published ref.
//!
//! A landing that `charliebot land` recorded names the commit it put on main. A rebase or a squash lands the work under
//! a sha other than the branch tip, so the recorded commit is the one verified. Without such a record, the branch tip
//! must reach that ref. Whether main holds the commit is decided by the landing owner (`land::standing`), and the
//! report of a work run that main holds reads it as landed.
//!
//! The record is read before the branch. A landing rebases the work branch one or more times and leaves the branch in
//! whatever shape its reflog gives, so a record that main holds decides the delivery whatever the branch tip is. One
//! fact overrides it: a commit that a reflog of the branch or its worktree dates after the record's write, which that
//! landing cannot hold.

use std::collections::BTreeSet;
use std::path::Path;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_core::git::{head_ref_args, heads_ref};
use charliebot_store::run_records::RunRecord;

use crate::git;
use crate::land::delivery::Delivery;
use crate::land::{self, LandingRecord, TaskLanding};
use crate::review_text;
use crate::work_branch;

/// What a work run's landing check decided: the delivered landing, or the reason it is not delivered.
pub(crate) struct WorkLanding {
  /// The base ref, the landed commit and the repository of a delivered landing. None when the work is not delivered.
  pub(crate) delivered: Option<(String, String, String)>,
  /// The commit that main holds for the work, when main holds one, whether or not the work is delivered.
  pub(crate) on_main: Option<String>,
  /// The note of the CI reds that a delivery does not count, or the refusal that names the fact that failed.
  pub(crate) reason: String,
}

impl WorkLanding {
  fn refused(reason: String) -> Self {
    Self { delivered: None, on_main: None, reason }
  }
}

/// The landing a work run delivers, or the reason it is not delivered.
///
/// The session's landing record is settled against main first. When main holds the record's commit, that commit is the
/// landed commit, whatever the branch tip is: a landing that rebased the branch one or more times leaves a tip the run
/// did not make, and the record still decides. A commit made on the branch or in its worktree after the record's
/// `pushed_at` refuses the delivery, since the record's commit does not hold it (see `commits_after_landing`). Only when main does not hold the record's commit, or the session has no
/// record, is the branch judged (see `branch_commit`), and a refusal then names the fact that failed.
pub(crate) async fn landing_for_work(
  work_run: &RunRecord,
  session_dir: &Path,
  session_cgroup: &SessionCgroupConfig,
) -> anyhow::Result<WorkLanding> {
  let (Some(repo_path), Some(branch_name), Some(base_branch), Some(worktree_path)) = (
    work_run.repo_path.as_deref(),
    work_run.branch_name.as_deref(),
    work_run.base_branch.as_deref(),
    work_run.worktree_path.as_deref(),
  ) else {
    return Ok(WorkLanding::refused(format!(
      "work run {} records no repo, branch, base and worktree to verify",
      work_run.id
    )));
  };
  let repo = Path::new(repo_path);
  let target = review_text::review_landing_target(base_branch);
  let settled = match land::read_landing_record(session_dir)? {
    Some(record) => {
      let ctx = TaskLanding::for_work(work_run, session_dir, session_cgroup).await?;
      Some(land::standing::settle(&ctx, record, None).await?)
    }
    None => None,
  };
  let record = settled.as_ref().map(|standing| &standing.record);
  let commit = match settled.as_ref().filter(|standing| standing.on_main) {
    Some(standing) => {
      let worktree = Path::new(worktree_path);
      let later = commits_after_landing(repo, branch_name, worktree, &standing.record).await?;
      if later > 0 {
        return Ok(WorkLanding {
          delivered: None,
          on_main: Some(standing.record.sha.clone()),
          reason: format!(
            "branch {branch_name} and its worktree's HEAD hold {later} commit(s) made after that landing"
          ),
        });
      }
      standing.record.sha.clone()
    }
    None => match branch_commit(repo_path, branch_name, worktree_path, &target, record).await? {
      Ok(commit) => commit,
      Err(refusal) => return Ok(WorkLanding::refused(refusal)),
    },
  };
  match land::delivery::check(repo, base_branch, record, &commit).await {
    Ok(Delivery::Clear { note }) => Ok(WorkLanding {
      delivered: Some((target, commit.clone(), repo_path.to_string())),
      on_main: Some(commit),
      reason: note,
    }),
    Ok(Delivery::Refused { reason }) => {
      Ok(WorkLanding { delivered: None, on_main: Some(commit), reason })
    }
    Err(error) => Ok(WorkLanding {
      delivered: None,
      on_main: Some(commit),
      reason: format!("the landing gate check failed: {error:#}"),
    }),
  }
}

/// The commits made after the write that `record` names and still held by the work branch or by the HEAD of its
/// worktree, which a run can move to a second branch. The landing's own rebases and squash come before that write, so
/// they do not count. Zero when the record names no write time. A branch or worktree that no longer exists has no reflog
/// to read.
async fn commits_after_landing(
  repo: &Path,
  branch_name: &str,
  worktree: &Path,
  record: &LandingRecord,
) -> anyhow::Result<usize> {
  let Some(pushed_at) = record.pushed_at.as_deref() else {
    return Ok(0);
  };
  let pushed_at = land::watch_clock::parse_time(pushed_at)?.unix_timestamp();
  let branch_ref = heads_ref(branch_name);
  let mut later = BTreeSet::new();
  if git::git_rev_parse(repo, branch_name).await.is_some() {
    later.extend(work_branch::held_commits_after(repo, &branch_ref, pushed_at).await?);
  }
  if worktree.is_dir() {
    // A detached HEAD names no ref, so it reads as another one than the work branch.
    let (_, head_ref, _) = git::git_stdout(
      worktree,
      &head_ref_args(),
      git::SUBPROCESS_GIT_READ_TIMEOUT_ASYNC,
      "git symbolic-ref",
    )
    .await;
    if head_ref.trim() != branch_ref {
      later.extend(work_branch::held_commits_after(worktree, "HEAD", pushed_at).await?);
    }
  }
  Ok(later.len())
}

/// The commit that the work branch delivers to `target`, or the refusal that names why it delivers none. Reached only
/// when main does not hold the record's commit, or the session has no record, so the record's state, when there is one,
/// is the fact named.
///
/// The branch must have made a commit of its own (see `work_branch::own_commits`). A branch that made none is refused:
/// as making no commit when a reset dropped its commits or it was not started from a task branch, and otherwise as
/// adding none of its own, which only a landing that the base holds can deliver. A branch that a reset or a rebase
/// moved onto a base commit holds that commit's history, so counting its commits past the creation point would count
/// the base's commits as its own. Otherwise each commit the branch adds past its creation point must reach the base's
/// ref, by ancestry or as a patch-equivalent commit (a rebasing merge gives new shas), and the landed commit is the one
/// that holds the branch's tip.
async fn branch_commit(
  repo_path: &str,
  branch_name: &str,
  worktree_path: &str,
  target: &str,
  record: Option<&LandingRecord>,
) -> anyhow::Result<Result<String, String>> {
  let repo = Path::new(repo_path);
  let Some(tip) = git::git_rev_parse(repo, branch_name).await else {
    return Ok(Err(format!("branch {branch_name} does not resolve in {repo_path}")));
  };
  let creation = match git::git_branch_creation_point(repo, branch_name).await {
    Ok(creation) => creation,
    Err(error) => {
      return Ok(Err(format!(
        "the creation point of work branch {branch_name} cannot be read: {error:#}"
      )));
    }
  };
  let own = match work_branch::own_commits(repo, branch_name, &tip, target).await {
    Ok(own) => own,
    Err(error) => {
      return Ok(Err(format!(
        "counting the commits of work branch {branch_name} failed: {error:#}"
      )));
    }
  };
  if own.count == 0 {
    if own.reset || !work_branch::created_from_task_branch(repo, branch_name).await? {
      return Ok(Err(
        work_branch::no_commit_reason(Path::new(worktree_path), branch_name, &tip, &creation)
          .await?,
      ));
    }
    let fact = record_fact(record);
    return Ok(Err(format!(
      "{fact}, and work branch {branch_name} adds no commit of its own, so only a landing that {target} holds can \
       deliver it"
    )));
  }
  match git::git_verify_branch_landed(repo, target, branch_name, &tip, &creation).await {
    Ok(landed_commit) => Ok(Ok(landed_commit)),
    Err(reason) => {
      let fact = record_fact(record);
      Ok(Err(format!("{fact}, and the branch tip {tip} does not verify on {target}: {reason}")))
    }
  }
}

/// The fact a refusal names when the session's landing record does not say the landing reached the base.
fn record_fact(record: Option<&LandingRecord>) -> String {
  match record {
    Some(record) => {
      let error = record.error.as_deref().map(|error| format!(": {error}")).unwrap_or_default();
      format!("the landing record holds state {}{error}", record.state)
    }
    None => "the task holds no landing record".to_string(),
  }
}

#[cfg(test)]
mod tests;
