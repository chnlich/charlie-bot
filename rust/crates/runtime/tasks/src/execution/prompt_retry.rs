//! The retry of a work or review launch that an unreadable prompt document refused. The run stays in its queue with the
//! held runs, so the held-run pass launches it again with each scan. After `PROMPT_LAUNCH_ATTEMPTS` refusals the run
//! ends as blocked, and its parent gets the report that names the document and the error.

use super::launch_types::LaunchSettlement;
use super::model::{LaunchKey, TaskExecutionAdapter};
use crate::dispatch::launch_withheld_stop_request_id;
use crate::prompts::TaskPromptError;
use charliebot_store::StoreResult;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RunKind, RunRecord};

/// The launches an unreadable prompt document may refuse before the run ends as blocked. The held-run pass launches a
/// held run once per scan, so this bounds the wait to this many scans.
pub(super) const PROMPT_LAUNCH_ATTEMPTS: u32 = 5;

/// Whether `error` is an unreadable prompt document that refuses a launch of `kind`. Only a work or review run is held
/// for it; a run of another kind keeps its own withheld path.
pub(super) fn is_unreadable_prompt_launch(error: &anyhow::Error, kind: RunKind) -> bool {
  matches!(kind, RunKind::Work | RunKind::Review)
    && error.downcast_ref::<TaskPromptError>().is_some_and(TaskPromptError::is_unreadable)
}

impl TaskExecutionAdapter {
  /// Refuse a launch that an unreadable prompt document stopped. The run is held in the queue until the document reads
  /// again. The refusal that reaches `PROMPT_LAUNCH_ATTEMPTS` ends the run as blocked, and the parent is woken with the
  /// report.
  pub(super) async fn refuse_prompt_launch(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    launch_prompt: Option<&str>,
    error: &anyhow::Error,
  ) -> StoreResult<LaunchSettlement> {
    let session_id = meta.id.as_str();
    let attempts = self.count_prompt_refusal(session_id, &run.id);
    tracing::error!(
      target: "charliebot_tasks",
      session_id,
      run_id = %run.id,
      attempts,
      error = %error,
      "task_prompt_launch_refused"
    );
    if attempts < PROMPT_LAUNCH_ATTEMPTS {
      let reason = format!("prompt document unreadable: {error}");
      return self.hold_queued_run(session_id, run, launch_prompt, &reason).await;
    }
    let reason = format!("prompt document unreadable after {attempts} launch attempts: {error}");
    self.clear_prompt_refusals(session_id, &run.id);
    let stop_request = launch_withheld_stop_request_id(&run.id);
    self.settle_withheld_run(meta, run, &reason, Some(&stop_request)).await?;
    Ok(LaunchSettlement { outcome: None, withheld: Some(format!("withheld: {reason}")) })
  }

  /// The launches an unreadable prompt document has refused for this run in this process.
  pub fn prompt_launch_refusals(&self, session_id: &str, run_id: &str) -> u32 {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    let state = self.launches.lock().expect("task execution launch state is not poisoned");
    state.prompt_refusals.get(&key).copied().unwrap_or(0)
  }

  /// Count one more refusal of the run and return the count.
  fn count_prompt_refusal(&self, session_id: &str, run_id: &str) -> u32 {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    let count = state.prompt_refusals.entry(key).or_insert(0);
    *count += 1;
    *count
  }

  /// Drop the run's refusal count. A launch that reads its prompts, a run that ends as blocked, and a held run that
  /// leaves the queue each drop it, so a later launch counts its refusals from zero.
  pub(super) fn clear_prompt_refusals(&self, session_id: &str, run_id: &str) {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .prompt_refusals
      .remove(&key);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_an_unreadable_prompt_document_refuses_a_work_or_review_launch() {
    let unreadable =
      anyhow::Error::new(TaskPromptError::unreadable("prompts/task_base.md is missing a section"));
    assert!(is_unreadable_prompt_launch(&unreadable, RunKind::Work));
    assert!(is_unreadable_prompt_launch(&unreadable, RunKind::Review));
    assert!(!is_unreadable_prompt_launch(&unreadable, RunKind::ManagerTurn));
    let unknown_kind = anyhow::Error::new(TaskPromptError::new("unknown task kind"));
    assert!(!is_unreadable_prompt_launch(&unknown_kind, RunKind::Work));
    assert!(!is_unreadable_prompt_launch(&anyhow::anyhow!("disk full"), RunKind::Work));
  }
}
