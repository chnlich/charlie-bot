//! The landing a work run delivers: the commit the delivery check verifies on the base's published ref.
//!
//! A landing that `charliebot land` recorded names the commit it put on main. A rebase or a squash lands the work under
//! a sha other than the branch tip, so the recorded commit is the one verified. Without such a record, the branch tip
//! must reach that ref. Whether main holds the commit is decided by the landing owner (`land::standing`), and the
//! report of a work run that main holds reads it as landed.

use std::path::Path;

use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_store::run_records::RunRecord;

use crate::git;
use crate::land::delivery::Delivery;
use crate::land::{self, GitHub, LandingRecord, TaskLanding};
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
/// The branch must have made a commit of its own (see `work_branch::own_commits`), or be a branch started from a task
/// branch that no reset dropped, whose inherited commits the review's landing put on the base. A branch that a reset or
/// a rebase moved onto a base commit holds that commit's history, so counting its commits past the creation point would
/// count the base's commits as its own.
///
/// The session's landing record is settled against main first. When main holds the record's commit, that commit is the
/// landed commit. A branch that made no commit of its own has no commit left to verify once its landing put the
/// inherited commits on the base, so its delivery is that record alone. Otherwise each commit the branch adds past its
/// creation point must reach the base's ref, by ancestry or as a patch-equivalent commit (a rebasing merge gives new
/// shas), and the landed commit is the one that holds the branch's tip. A refusal names the fact that failed.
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
  let Some(tip) = git::git_rev_parse(repo, branch_name).await else {
    return Ok(WorkLanding::refused(format!("branch {branch_name} does not resolve in {repo_path}")));
  };
  let creation = match git::git_branch_creation_point(repo, branch_name).await {
    Ok(creation) => creation,
    Err(error) => {
      return Ok(WorkLanding::refused(format!(
        "the creation point of work branch {branch_name} cannot be read: {error:#}"
      )));
    }
  };
  let target = review_text::review_landing_target(base_branch);
  let own = match work_branch::own_commits(repo, branch_name, &tip, &target).await {
    Ok(own) => own,
    Err(error) => {
      return Ok(WorkLanding::refused(format!("counting the commits of work branch {branch_name} failed: {error:#}")));
    }
  };
  if own.count == 0 && (own.reset || !work_branch::created_from_task_branch(repo, branch_name).await?) {
    let reason = work_branch::no_commit_reason(Path::new(worktree_path), branch_name, &tip, &creation).await?;
    return Ok(WorkLanding::refused(reason));
  }
  let (settled, landing_ctx) = match land::read_landing_record(session_dir)? {
    Some(record) => {
      let ctx = TaskLanding::for_work(work_run, session_dir, session_cgroup).await?;
      let standing = land::standing::settle_completed(&GitHub::default(), &ctx, record, None).await?;
      (Some(standing), Some(ctx))
    }
    None => (None, None),
  };
  let recorded = settled.as_ref().filter(|standing| standing.on_main).map(|standing| standing.record.sha.clone());
  let commit = match recorded {
    Some(sha) => sha,
    None if own.count == 0 => {
      let fact = record_fact(settled.as_ref().map(|standing| &standing.record));
      return Ok(WorkLanding::refused(format!(
        "{fact}, and work branch {branch_name} adds no commit of its own, so only a landing that {target} holds can \
         deliver it"
      )));
    }
    None => match git::git_verify_branch_landed(repo, &target, branch_name, &tip, &creation).await {
      Ok(landed_commit) => landed_commit,
      Err(reason) => {
        let fact = record_fact(settled.as_ref().map(|standing| &standing.record));
        return Ok(WorkLanding::refused(format!(
          "{fact}, and the branch tip {tip} does not verify on {target}: {reason}"
        )));
      }
    },
  };
  let record = settled.as_ref().map(|standing| &standing.record);
  match land::delivery::check(&GitHub::default(), landing_ctx.as_ref(), repo, base_branch, record, &commit).await {
    Ok(Delivery::Clear { note }) => Ok(WorkLanding {
      delivered: Some((target, commit.clone(), repo_path.to_string())),
      on_main: Some(commit),
      reason: note,
    }),
    Ok(Delivery::Refused { reason }) => Ok(WorkLanding { delivered: None, on_main: Some(commit), reason }),
    Err(error) => Ok(WorkLanding {
      delivered: None,
      on_main: Some(commit),
      reason: format!("the landing gate check failed: {error:#}"),
    }),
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
