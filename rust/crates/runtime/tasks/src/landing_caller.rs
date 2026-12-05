//! Who may land a task: the caller check that every landing and merge verb runs before it acts.
//!
//! The caller is the run that the token in `CHARLIEBOT_RUN_TOKEN` names. The token is verified with the operator access
//! key. A call that carries no token is not an agent run and passes. Two rules refuse a verified caller:
//!
//! - a review run whose work run delivered no commit only verifies its report (`landing_refusal`);
//! - the work run of an implement task never lands its own change: the review run lands an implement task after its
//!   clean verdict (`implement_work_refusal`).
//!
//! `charliebot land`, `charliebot land queue run` and `charliebot land queue pr-merge` (and `run --pr-merge`) each call
//! `refuse_caller` before they touch the landing queue, a PR or a trigger, so one check covers every verb that lands or
//! merges.

use std::path::Path;

use charliebot_core::config::sessions_dir_in;
use charliebot_core::credentials::load_credentials;
use charliebot_core::run_kind::RunKind;
use charliebot_core::run_token;
use charliebot_store::layout;
use charliebot_store::metadata::{TaskSpec, TaskType, read_session_metadata};
use charliebot_store::run_records::{self, RunRecord};

/// Refuse a landing or merge call from a run that may not make it. A call that names its session (`call_session`) needs
/// a token that binds that session; a call that names none acts on the token's own session.
pub fn refuse_caller(home: &Path, caller_run_token: Option<&str>, call_session: Option<&str>) -> anyhow::Result<()> {
  let Some(token) = caller_run_token else {
    return Ok(());
  };
  let key = load_credentials(home)?.require_access_key()?;
  let claims = run_token::verify_run_token(token, &key)
    .map_err(|error| anyhow::anyhow!("the run token of the landing call does not verify: {error}"))?;
  if let Some(session) = call_session {
    anyhow::ensure!(
      claims.session_id == session,
      "the run token names session {} but the landing call acts on session {session}",
      claims.session_id
    );
  }
  let session_dir = sessions_dir_in(home).join(&claims.session_id);
  let path = layout::runs_dir(&session_dir).join(&claims.run_id).join(run_records::RUN_METADATA_NAME);
  let caller = run_records::read_run_record_file(&path)
    .map_err(|error| anyhow::anyhow!("reading the caller run record {}: {error}", path.display()))?;
  if let Some(refusal) = landing_refusal(&caller) {
    anyhow::bail!("{refusal}");
  }
  let task = session_task(&session_dir)?;
  if let Some(refusal) = implement_work_refusal(&caller, task.as_ref()) {
    anyhow::bail!("{refusal}");
  }
  Ok(())
}

/// The refusal for a `charliebot land` call that a review run of a repo task makes when its work delivered no commit,
/// or when its record holds no count. `None` lets the call through, and every other caller passes unchanged.
pub(crate) fn landing_refusal(caller: &RunRecord) -> Option<String> {
  if caller.kind != RunKind::Review || caller.repo_path.as_deref().is_none_or(str::is_empty) {
    return None;
  }
  let work = caller.review_of_run_id.as_deref().unwrap_or_default();
  match caller.work_commits {
    Some(count) if count > 0 => None,
    Some(_) => Some(format!(
      "review run {} refuses to land: work run {work} delivered no commit, so this review only verifies its report \
       and does not land. The delegator should resolve the blocker the report names and re-dispatch the task.",
      caller.id
    )),
    None => Some(format!(
      "review run {} refuses to land: its record holds no commit count for work run {work}, so the work side's \
       delivery cannot be verified. The delegator should re-dispatch the task.",
      caller.id
    )),
  }
}

/// The refusal for the work run of an implement task that calls a landing or merge verb. Every other run passes: the
/// work run of a quick-edit or script-run task, and of a task whose record names no type, lands as it always has.
pub(crate) fn implement_work_refusal(caller: &RunRecord, task: Option<&TaskSpec>) -> Option<String> {
  let implement = task.and_then(|task| task.task_type) == Some(TaskType::Implement);
  (caller.kind == RunKind::Work && implement).then(|| {
    format!(
      "work run {} refuses to land: the review run lands an implement task after its clean verdict. This run stops \
       after its commit and reports it; the review run lands the change.",
      caller.id
    )
  })
}

/// The task spec of a session. A session whose metadata is missing or unreadable is an error, because the caller check
/// cannot tell whether the caller's task is an implement task.
fn session_task(session_dir: &Path) -> anyhow::Result<Option<TaskSpec>> {
  let path = layout::metadata_path(session_dir);
  let meta = read_session_metadata(&path)
    .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?
    .ok_or_else(|| anyhow::anyhow!("{} has no session metadata", path.display()))?;
  Ok(meta.task)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn run(kind: &str) -> RunRecord {
    serde_json::from_value(json!({
      "id": "run-1",
      "session_id": "task-session",
      "kind": kind,
    }))
    .expect("the run record parses")
  }

  fn task(task_type: Option<&str>) -> TaskSpec {
    serde_json::from_value(json!({ "goal": "a synthetic goal", "task_type": task_type })).expect("the task spec parses")
  }

  #[test]
  fn the_work_run_of_an_implement_task_is_the_only_work_run_refused() {
    let implement = task(Some("implement"));
    assert!(implement_work_refusal(&run("work"), Some(&implement)).is_some_and(|refusal| refusal.contains("run-1")));
    assert_eq!(implement_work_refusal(&run("review"), Some(&implement)), None);
    assert_eq!(implement_work_refusal(&run("manager_turn"), Some(&implement)), None);
    for quick in [Some("quick-edit"), Some("script-run"), None] {
      assert_eq!(implement_work_refusal(&run("work"), Some(&task(quick))), None);
    }
    assert_eq!(implement_work_refusal(&run("work"), None), None);
  }

  #[test]
  fn a_run_without_a_repository_has_no_count_and_no_refusal() {
    let run: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
    }))
    .expect("the review run record parses");
    assert_eq!(landing_refusal(&run), None);
  }

  #[test]
  fn a_review_run_refuses_on_a_zero_count_and_on_a_missing_count_and_passes_on_a_commit() {
    let mut run: RunRecord = serde_json::from_value(json!({
      "id": "review-run",
      "session_id": "task-session",
      "kind": "review",
      "review_of_run_id": "work-run",
      "repo_path": "/repo",
      "work_commits": 0,
    }))
    .expect("the review run record parses");
    assert!(landing_refusal(&run).is_some_and(|refusal| refusal.contains("work-run")));
    run.work_commits = None;
    assert!(landing_refusal(&run).is_some());
    run.work_commits = Some(2);
    assert_eq!(landing_refusal(&run), None);
  }
}
