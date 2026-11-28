//! The landing a work run delivers: the commit the delivery check verifies on the base's published ref.
//!
//! A landing that `charliebot land` recorded names the commit it put on main. A rebase or a squash lands the work under
//! a sha other than the branch tip, so the recorded commit is the one verified. Without such a record, the branch tip
//! must reach that ref.

use std::path::Path;

use charliebot_store::run_records::RunRecord;

use crate::git;
use crate::land::{self, LandingRecord};
use crate::review_text;

/// The landing a work run delivers, or the reason it delivers none.
///
/// The branch must add a commit of its own past its creation point. A branch that adds nothing points at a commit the
/// base already holds, so the ancestry check alone would pass it; the creation point tells the two cases apart.
///
/// When the session's landing record says the landing reached the base, its commit is the landed commit, and it must
/// reach the base's published ref after a fetch. Otherwise the branch tip must reach that ref. A refusal names the fact
/// that failed.
pub(crate) async fn landing_for_work(
  work_run: &RunRecord,
  session_dir: &Path,
) -> anyhow::Result<(Option<(String, String, String)>, String)> {
  let (Some(repo_path), Some(branch_name), Some(base_branch)) =
    (work_run.repo_path.as_deref(), work_run.branch_name.as_deref(), work_run.base_branch.as_deref())
  else {
    return Ok((None, format!("work run {} records no repo, branch and base to verify", work_run.id)));
  };
  let repo = Path::new(repo_path);
  let Some(tip) = git::git_rev_parse(repo, branch_name).await else {
    return Ok((None, format!("branch {branch_name} does not resolve in {repo_path}")));
  };
  let creation = match git::git_branch_creation_point(repo, branch_name).await {
    Ok(creation) => creation,
    Err(error) => {
      return Ok((None, format!("the creation point of work branch {branch_name} cannot be read: {error:#}")));
    }
  };
  match git::git_rev_list_count_checked(repo, &format!("{creation}..{tip}")).await {
    Ok(0) => {
      return Ok((
        None,
        format!(
          "the work branch {branch_name} adds no commit to {base_branch}: its tip {tip} is already reachable \
           from its creation point {creation}"
        ),
      ));
    }
    Ok(_) => {}
    Err(error) => {
      return Ok((None, format!("counting the commits of work branch {branch_name} failed: {error:#}")));
    }
  }
  let target = review_text::review_landing_target(base_branch);
  let record = land::read_landing_record(session_dir)?;
  let commit = match record.as_ref().filter(|record| land::is_landed(&record.state)) {
    Some(record) => {
      let (landed, reason) = git::git_verify_commit_landed(repo, &target, &record.sha).await;
      if !landed {
        return Ok((
          None,
          format!("the landing record names {} as landed, but it does not verify on {target}: {reason}", record.sha),
        ));
      }
      // A tip committed after the landed commit is work the landing does not carry, even when the record names a
      // commit that reached the base. A tip equal to the landed commit has no later commit to judge.
      if record.sha != tip
        && git::git_committer_time(repo, &tip).await? > git::git_committer_time(repo, &record.sha).await?
      {
        return Ok((
          None,
          format!(
            "the landing record names {} as landed, but the branch tip {tip} was committed after it, so the landing \
             does not carry the tip",
            record.sha
          ),
        ));
      }
      record.sha.clone()
    }
    None => {
      let (landed, reason) = git::git_verify_commit_landed(repo, &target, &tip).await;
      if !landed {
        return Ok((
          None,
          format!("{}, and the branch tip {tip} does not verify on {target}: {reason}", record_fact(record.as_ref())),
        ));
      }
      tip
    }
  };
  match land::landed_without_gate_blocker(repo, base_branch, record.as_ref()).await {
    Ok(Some(blocker)) => Ok((None, blocker)),
    Ok(None) => Ok((Some((target, commit, repo_path.to_string())), String::new())),
    Err(error) => Ok((None, format!("the landing gate check failed: {error:#}"))),
  }
}

/// The fact a refusal names when the session's landing record does not say the landing reached the base.
fn record_fact(record: Option<&LandingRecord>) -> String {
  match record {
    Some(record) => format!("the landing record holds state {}", record.state),
    None => "the task holds no landing record".to_string(),
  }
}
