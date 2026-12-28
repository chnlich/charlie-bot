//! The trial of the shorter worker rules: which prompt docs a run's base and worker sections come from.
//!
//! Work runs of the sessions in the short half read `prompts/task_base_short.md` and `prompts/worker_short.md`. Every
//! other run reads the full files. The trial ends by keeping one pair of files and deleting this module, the other pair
//! and `rust/crates/app/structure/tests/short_rules_digest.rs`.

use charliebot_core::run_kind::RunKind;
use charliebot_store::metadata::TaskType;

use crate::spawner_prompt::{TASK_BASE_PROMPT_FILE, WORKER_PROMPT_FILE};

/// The file names, under `prompts/`, of the docs that hold a run's base sections and its worker sections.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RuleFiles {
  pub(super) base: &'static str,
  pub(super) worker: &'static str,
}

const FULL: RuleFiles = RuleFiles { base: TASK_BASE_PROMPT_FILE, worker: WORKER_PROMPT_FILE };
const SHORT: RuleFiles = RuleFiles { base: "task_base_short.md", worker: "worker_short.md" };

/// The rule files of one run: the short pair for a work run that takes the worker contract in a session of the short
/// half, else the full pair. Verify and cold-read tasks take contracts of their own.
pub(super) fn rule_files(kind: &str, task_type: TaskType, session_id: &str) -> RuleFiles {
  let takes_worker_contract =
    kind == RunKind::Work.as_str() && !matches!(task_type, TaskType::Verify | TaskType::ColdRead);
  if takes_worker_contract && in_short_half(session_id) { SHORT } else { FULL }
}

/// The split rule: a session is in the short half when the last character of its id, a lowercase hex digit of the UUID,
/// is one of `89abcdef`. An id that ends in `0` to `7` is in the other half.
fn in_short_half(session_id: &str) -> bool {
  session_id.ends_with(['8', '9', 'a', 'b', 'c', 'd', 'e', 'f'])
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::Path;

  use charliebot_core::RepoRoot;
  use charliebot_core::git::heads_ref;
  use charliebot_store::metadata::{SessionMetadata, TaskProfile, TaskSpec};

  use super::super::prompt_doc_path;
  use super::super::sources::worker_kind_rule_segments;
  use super::*;

  const SHORT_HALF_SESSION: &str = "0d3f1419-cc13-5ed2-bc84-f271847aaed8";
  const FULL_HALF_SESSION: &str = "0d3f1419-cc13-5ed2-bc84-f271847aaed7";
  const GRANTED_BRANCH: &str = "granted";

  /// The prompt docs that a run names as its sources. Each segment's text must come from the doc it names.
  fn docs_read(session_id: &str, task_type: TaskType, kind: RunKind) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let repo = RepoRoot::new(Some(path.into_os_string())).expect("repo root is valid");
    let mut meta = SessionMetadata::new(session_id, "Worker", TaskProfile::Worker);
    meta.task = Some(TaskSpec {
      goal: "goal".to_string(),
      repo_path: Some("/tmp/repo".to_string()),
      task_type: Some(task_type),
      force_push_branch: Some(GRANTED_BRANCH.to_string()),
      ..TaskSpec::default()
    });
    let segments =
      worker_kind_rule_segments(&repo, kind.as_str(), &meta, None).expect("the rules render");
    let mut docs = Vec::new();
    for segment in segments {
      let doc = segment.sources[0].source_ref.clone();
      if [FULL.base, FULL.worker, SHORT.base, SHORT.worker]
        .iter()
        .any(|file| prompt_doc_path(file) == doc)
      {
        let source = fs::read_to_string(repo.path().join(&doc)).expect("the doc reads");
        let source = source.replace("{{ref}}", &heads_ref(GRANTED_BRANCH));
        for line in segment.text.lines() {
          assert!(source.contains(line), "{doc} does not hold: {line}");
        }
        docs.push(doc);
      }
    }
    docs
  }

  #[test]
  fn only_a_work_run_of_the_short_half_reads_the_short_files() {
    let full = ["prompts/task_base.md", "prompts/worker.md", "prompts/worker.md"];
    let short =
      ["prompts/task_base_short.md", "prompts/worker_short.md", "prompts/worker_short.md"];
    let implement = TaskType::Implement;
    // The third doc is the source of the force-push clause.
    assert_eq!(docs_read(SHORT_HALF_SESSION, implement, RunKind::Work), short);
    assert_eq!(docs_read(FULL_HALF_SESSION, implement, RunKind::Work), full);
    for session in [SHORT_HALF_SESSION, FULL_HALF_SESSION] {
      assert_eq!(docs_read(session, implement, RunKind::Review), full[..1]);
      assert_eq!(docs_read(session, TaskType::Verify, RunKind::Work), full[..1]);
      assert_eq!(docs_read(session, implement, RunKind::Iteration), full);
    }
  }
}
