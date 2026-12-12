//! The landing record proof for a completion claim on the base or on an approved task branch.

use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RunKind, RunRecord};

use crate::delivery_mode::{self, Delivery};
use crate::land::{self, LandingRecord};
use crate::review_text;

/// Whether the task's landing record proves the branch and commit carried by completion evidence.
pub(crate) fn record_mismatch(
  meta: &SessionMetadata,
  runs: &[RunRecord],
  record: Option<&LandingRecord>,
  branch: &str,
  commit: &str,
) -> Option<String> {
  let Some(record) = record else {
    return Some("the task has no landing record".to_string());
  };
  match delivery_mode::of_task(meta.task.as_ref()) {
    Delivery::Land => {
      if !land::is_landed(&record.state) {
        return Some(format!("the landing record holds state {}, not a completed landing", record.state));
      }
      if !same_published_branch(branch, &record.base) {
        return Some(format!("the landing record names base {}, not {branch}", record.base));
      }
    }
    Delivery::Branch => {
      if record.state != land::STATE_APPROVED_NOT_LANDED {
        return Some(format!("the branch delivery record holds state {}, not approved-not-landed", record.state));
      }
      if !runs
        .iter()
        .filter(|run| run.kind == RunKind::Work)
        .filter_map(|run| run.branch_name.as_deref())
        .any(|work_branch| same_published_branch(branch, work_branch))
      {
        return Some(format!("the record does not approve task branch {branch}"));
      }
      let base_branch = meta
        .task
        .as_ref()
        .and_then(|task| task.base_branch.as_deref())
        .or_else(|| runs.iter().find_map(|run| run.base_branch.as_deref()));
      if base_branch.is_some_and(|base| !same_published_branch(base, &record.base)) {
        return Some(format!("the branch delivery record names base {}, not the task base", record.base));
      }
    }
  }
  if record.sha != commit {
    return Some(format!("the landing record holds commit {}, not {commit}", record.sha));
  }
  None
}

fn same_published_branch(left: &str, right: &str) -> bool {
  review_text::review_published_branch(left) == review_text::review_published_branch(right)
}
