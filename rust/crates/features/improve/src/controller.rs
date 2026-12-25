//! The improve sequence controller. It owns every Run whose `sequence_ref.kind` is `improve`. At startup it takes over
//! the running loops of a server that is gone (`resume`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail};
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::sequence::{
  EndedRunStop, QuotaFailure, SequenceBinding, SequenceController, SequenceTree,
};
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_store::RunRecord;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_tasks::task_runtime::TaskRuntime;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::LOG_TARGET;
use crate::command::{self, LoopStatus};
use crate::resume;
use crate::sequence::{
  SEQUENCE_KIND, close_ended_loop_child, improve_child_id, improve_close_request_id,
  is_improve_child_request,
};

/// The improve controller. It keeps no loop state: the iteration context is composed by the runner, which holds the
/// repo root. The task objects run the loops it takes over at startup.
#[derive(Default)]
pub struct ImproveSequenceController {
  tasks: Late<TaskRuntime>,
}

impl SequenceController for ImproveSequenceController {
  fn sequence_kind(&self) -> &'static str {
    SEQUENCE_KIND
  }

  fn redrive<'a>(
    &'a self,
    _session_id: &'a str,
    _tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { bail!("improve iteration replay is not supported") })
  }

  /// The launch text is the full iteration context: the runner composes it with the repo root (the hook receives no
  /// startup state). This hook checks that the Run belongs to this controller.
  fn launch_context<'a>(
    &'a self,
    _meta: &'a SessionMetadata,
    run: &'a RunRecord,
    launch_text: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async move {
      let seq = run.sequence_ref.as_ref().filter(|seq| seq.kind == SEQUENCE_KIND).with_context(|| {
        format!("iteration run {} carries no improve sequence_ref; the controller that registered it is broken", run.id)
      })?;
      tracing::debug!(target: LOG_TARGET, run_id = %run.id, owner_ref = %seq.owner_ref, "improve_launch_context");
      Ok(Some(launch_text.to_string()))
    })
  }

  fn after_run<'a>(
    &'a self,
    _session_id: &'a str,
    run: &'a RunRecord,
    _quota: Option<&'a QuotaFailure>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move { close_loop_for_run(run, tree).await })
  }

  fn recover_run<'a>(
    &'a self,
    _session_id: &'a str,
    run: &'a RunRecord,
    _outcome: Option<&'a str>,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      // The close step is idempotent by its request id, so recovery counts no follow-up.
      close_loop_for_run(run, tree).await?;
      Ok(false)
    })
  }

  fn reconcile_interrupted<'a>(
    &'a self,
    tree: &'a dyn SequenceTree,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let takeovers = resume::reconcile_interrupted_sequences(tree.config(), tree, None).await?;
      resume::spawn_takeovers(&self.tasks, takeovers);
      Ok(())
    })
  }

  fn binding(&self, _session_id: &str) -> Option<Arc<dyn SequenceBinding>> {
    None
  }

  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn holds_trigger_inputs(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
  ) -> anyhow::Result<bool> {
    let Some(parent) = meta.task_parent_id.as_deref() else { return Ok(false) };
    let loops = command::loops_dir_of(&cfg.sessions_dir().join(parent));
    if !loops.is_dir() {
      return Ok(false);
    }
    for entry in std::fs::read_dir(&loops)? {
      let loop_id = entry?.file_name().to_str().and_then(|name| name.parse::<i64>().ok());
      if loop_id.is_some_and(|loop_id| improve_child_id(parent, loop_id) == meta.id) {
        return Ok(true);
      }
    }
    Ok(false)
  }

  fn continues_outside_stop(&self) -> bool {
    // The loop awaits the continuation of a stopped iteration (`outside_stop` in this crate).
    true
  }

  fn resumes_reopened_worker(&self, request_id: Option<&str>) -> bool {
    // A loop's worker child runs one iteration per loop, so a message that reopens it starts no conversation.
    !request_id.is_some_and(is_improve_child_request)
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    HashMap::new()
  }

  fn bound_session_ids(&self) -> Option<Vec<String>> {
    Some(Vec::new())
  }

  fn ended_run_stop(
    &self,
    cfg: &CharlieBotConfig,
    run: &RunRecord,
  ) -> anyhow::Result<Option<EndedRunStop>> {
    let seq = run
      .sequence_ref
      .as_ref()
      .with_context(|| format!("run {} carries no sequence_ref", run.id))?;
    let (session_id, loop_id) = loop_of_owner_ref(&seq.owner_ref)?;
    if command::require_loop_state(cfg, session_id, loop_id)?.status != LoopStatus::Stopped {
      return Ok(None);
    }
    // The loop's close request id: the close step later stops the same run under it, so the run keeps one stop fact.
    Ok(Some(EndedRunStop {
      reason: format!("improve loop {loop_id} is stopped"),
      stop_request: improve_close_request_id(loop_id),
    }))
  }
}

/// The session and the loop id that an `owner_ref` names: `<sessions>/<session>/loops/<loop id>`.
fn loop_of_owner_ref(owner_ref: &str) -> anyhow::Result<(&str, i64)> {
  let loop_dir = Path::new(owner_ref);
  let session_id = loop_dir
    .parent()
    .and_then(Path::parent)
    .and_then(Path::file_name)
    .and_then(|name| name.to_str())
    .with_context(|| format!("owner_ref {owner_ref} names no session directory"))?;
  let loop_id = loop_dir
    .file_name()
    .and_then(|name| name.to_str())
    .and_then(|name| name.parse::<i64>().ok())
    .with_context(|| format!("owner_ref {owner_ref} names no loop id"))?;
  Ok((session_id, loop_id))
}

/// The owning loop's close step, run and located through the Run's `owner_ref`.
async fn close_loop_for_run(run: &RunRecord, tree: &dyn SequenceTree) -> anyhow::Result<()> {
  let seq =
    run.sequence_ref.as_ref().with_context(|| format!("run {} carries no sequence_ref", run.id))?;
  let (session_id, loop_id) = loop_of_owner_ref(&seq.owner_ref)?;
  close_ended_loop_child(tree, tree.config(), session_id, loop_id).await;
  Ok(())
}

/// The improve controller, registered under its sequence kind.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  let controller = ImproveSequenceController { tasks: tasks.clone() };
  registry.sequence_controller(SEQUENCE_KIND, Arc::new(controller))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::sequence::improve_child_request_id;

  #[test]
  fn a_loop_worker_does_not_resume_on_reopen_and_other_workers_do() {
    let controller = ImproveSequenceController::default();
    assert!(!controller.resumes_reopened_worker(Some(&improve_child_request_id(7))));
    assert!(
      controller.resumes_reopened_worker(Some("cron:nightly:2026-11-06T03:00:00-08:00:leaf"))
    );
    assert!(controller.resumes_reopened_worker(None));
  }
}
