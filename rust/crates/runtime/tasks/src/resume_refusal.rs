//! A launched run whose resume the server refuses closes at start.
//!
//! The refusal is a run whose backend or model does not resolve (`resolve_run_backend`): a backend that
//! `backends.options` no longer names, or a run that records no backend or no model. The launch path lands that same
//! resolution error as a failed run and reports it to the parent. A resume that met it stayed open until a manager
//! cancelled the run, so the resume lands it the same way: a live process is ended first, then the run fails with the
//! refusal text.
//! This is not the upstream-refusal set in `recovery_refusal`, which keeps a node out of its passes.

use anyhow::Context;
use charliebot_agents::transport::identity::ProcessIdentity;
use charliebot_agents::transport::kill;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::run_records::{RunKind, RunOutcomeKind, RunRecord};

use crate::execution::TaskExecutionAdapter;
use crate::later_run::later_run_follows_in_store;
use crate::master_state::ResumeLiveness;

impl TaskExecutionAdapter {
  /// Close a run whose resume the server refuses. A live process of the run is ended first, as a failed run's end
  /// ends its process; then the run lands failed with the refusal text, and the parent hears the failure.
  pub(crate) async fn land_resume_refusal(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    error: &anyhow::Error,
    is_alive: &ResumeLiveness,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    tracing::error!(
      target: "charliebot_tasks",
      session_id,
      run_id = %run.id,
      error = %format!("{error:#}"),
      "task_resume_refused"
    );
    if let Some(pid) = run.pid
      && is_alive()
    {
      let identity = ProcessIdentity { pid, pid_start: run.pid_start.clone() };
      let home = self.features.config.get()?.charliebot_home.clone();
      kill::kill_owned_group_escalating_for_identity(&identity, &home, || is_alive())
        .await
        .with_context(|| {
          format!("ending the live process of refused run {} before it closes", run.id)
        })?;
    }
    // The launch path names a backend that does not resolve as a `ValueError`; the refusal lands under the same label.
    self.land_launch_failure(meta, run, error, "ValueError").await;
    if meta.profile == TaskProfile::Manager {
      // A worker's failed end reports itself to its parent; a manager turn's failed end does not, so the refusal
      // reports here. A later turn that goes on is named in the report, so the parent does not dispatch the same work
      // again.
      let refusal = format!("{error:#}");
      let later_turn_goes_on =
        later_run_follows_in_store(&self.features.store, session_id, run, &[RunKind::ManagerTurn])?;
      let summary = if later_turn_goes_on {
        format!("this turn could not start: {refusal}; a later turn of the same session goes on")
      } else {
        refusal
      };
      self
        .report_failure_to_parent(session_id, run, RunOutcomeKind::Failed.as_str(), Some(&summary))
        .await?;
    }
    Ok(())
  }
}
