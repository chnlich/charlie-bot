//! The structured `result_refs` a completion evidence may name: run, spec, review and landing refs.

use std::collections::{HashMap, HashSet};

use charliebot_store::TaskFacts;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RunKind, RunOutcomeKind, RunRecord};

use crate::completion::TaskCompletion;
use crate::completion_evidence::{
  CompletionEvidence, LANDING_REF_PREFIX, REVIEW_REF_PREFIX, RUN_REF_PREFIX, SPEC_REF_PREFIX,
};
use crate::review_text;

impl TaskCompletion {
  pub(super) fn structured_ref_blockers(
    &self,
    meta: &SessionMetadata,
    result_ref: &str,
    records: &HashMap<String, RunRecord>,
    facts: &TaskFacts,
    evidence: &CompletionEvidence,
  ) -> Vec<String> {
    let mut blockers = Vec::new();
    if let Some(run_id) = result_ref.strip_prefix(RUN_REF_PREFIX) {
      if !records.contains_key(run_id) {
        blockers.push(format!("result ref {result_ref} does not name a Run of task {}", meta.id));
      }
    } else if let Some(spec_hash) = result_ref.strip_prefix(SPEC_REF_PREFIX) {
      let claimed_ids = if evidence.run_ids.is_empty() {
        records.keys().map(String::as_str).collect::<Vec<_>>()
      } else {
        evidence.run_ids.iter().map(String::as_str).collect::<Vec<_>>()
      };
      let pinned = claimed_ids
        .iter()
        .filter_map(|run_id| records.get(*run_id).and_then(|run| run.task_spec_hash.as_deref()))
        .collect::<HashSet<_>>();
      if !pinned.contains(spec_hash) {
        blockers.push(format!(
          "result ref {result_ref} does not match the task spec pinned by this task's runs"
        ));
      }
    } else if let Some(review_id) = result_ref.strip_prefix(REVIEW_REF_PREFIX) {
      match records.get(review_id) {
        // A conditions check is the review ref of a script-run that its check ran; a review ref names either run kind.
        Some(run)
          if matches!(run.kind, RunKind::Review | RunKind::ConditionsCheck)
            && run.session_id == meta.id =>
        {
          if facts.run_outcomes.get(review_id).map(String::as_str)
            != Some(RunOutcomeKind::Success.as_str())
          {
            blockers.push(format!(
              "result ref {result_ref} names a review without a successful run_finished fact"
            ));
          }
        }
        _ => blockers
          .push(format!("result ref {result_ref} does not name a review Run of task {}", meta.id)),
      }
    } else if let Some(body) = result_ref.strip_prefix(LANDING_REF_PREFIX) {
      let (branch, commit) = body.split_once('@').unwrap_or((body, ""));
      if branch.is_empty() || commit.is_empty() {
        blockers.push(format!("result ref {result_ref} must be landed:<branch>@<commit>"));
      } else {
        let mut base_branches = records
          .values()
          .filter_map(|run| run.base_branch.as_deref())
          .map(str::to_string)
          .collect::<HashSet<_>>();
        if let Some(base_branch) = meta.task.as_ref().and_then(|task| task.base_branch.as_deref()) {
          base_branches.insert(base_branch.to_string());
        }
        let targets = base_branches
          .iter()
          .flat_map(|base| [base.clone(), review_text::review_landing_target(base)])
          .collect::<HashSet<_>>();
        if !base_branches.is_empty() && !targets.contains(branch) {
          let mut bases = base_branches.into_iter().collect::<Vec<_>>();
          bases.sort();
          blockers.push(format!(
            "result ref {result_ref} lands on {branch}; this task's runs target {}",
            bases.join(", ")
          ));
        }
      }
    }
    blockers
  }
}
