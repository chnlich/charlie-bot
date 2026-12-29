//! The process-local retry of one node's recovery pass: after an end landing ran out of space, and
//! after a failed pass, until a try settles or the server stops.

use std::future::Future;
use std::time::Duration;

use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::RunRecord;

use super::reconcile_node;
use super::shared::PassCounters;
use crate::execution::TaskExecutionAdapter;

pub(super) const DRIVEN_RUN_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(10);

impl TaskExecutionAdapter {
  /// Start the node's end-landing retry task; a second request for the node is a no-op.
  pub(crate) fn start_run_end_landing_retry(&self, session_id: &str, run_id: Option<&str>) {
    start_end_landing_retry(self.clone(), session_id, run_id, None)
  }

  /// The same retry for a node whose recovery pass failed just now. Its first try waits one
  /// interval, and each try leaves alone a node that closed or whose work went on.
  pub(crate) fn start_failed_pass_retry(&self, session_id: &str) {
    start_end_landing_retry(self.clone(), session_id, None, Some(UtcDateTime::now()))
  }
}

/// What one try of a node's retry did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Attempt {
  /// The pass completed: the failure is no longer written down.
  Done,
  /// The node needs no pass in this process; a recorded failure stays for the next boot.
  Left,
  /// A run of this process is at work on the node; the next try asks again.
  Wait,
}

/// Start the node's end-landing retry task (`start_run_end_landing_retry`, and
/// `start_failed_pass_retry`, which passes `failed_at`). A second request for the node is a no-op,
/// and the task is process-local: the next boot's pass takes over after a stop.
fn start_end_landing_retry(
  adapter: TaskExecutionAdapter,
  session_id: &str,
  run_id: Option<&str>,
  failed_at: Option<UtcDateTime>,
) {
  let session = session_id.to_string();
  let run = run_id.map(str::to_string);
  let inserted = adapter
    .recovery
    .landing_retries
    .lock()
    .expect("landing retry set is not poisoned")
    .insert(session.clone());
  if !inserted {
    return;
  }
  let interval = adapter.recovery.landing_retry_interval();
  let stop = adapter.features.services.startup_stop.clone();
  tokio::spawn(async move {
    wait_for_triggering_run_release(|| {
      run.as_deref().is_some_and(|run_id| adapter.drives_run(&session, run_id))
    })
    .await;
    let pass_adapter = adapter.clone();
    let pass_session = session.clone();
    let retries = retry_until_settled(interval, &session, run.as_deref(), failed_at, move || {
      let adapter = pass_adapter.clone();
      let session = pass_session.clone();
      async move { retry_attempt(&adapter, &session, failed_at).await }
    });
    let outcome = tokio::select! {
      outcome = retries => Some(outcome),
      () = stop.cancelled() => None,
    };
    adapter
      .recovery
      .landing_retries
      .lock()
      .expect("landing retry set is not poisoned")
      .remove(&session);
    // A pass that the stop request cut short proves nothing.
    if outcome == Some(Attempt::Done) && !stop.is_cancelled() {
      match adapter.clear_failed_node(&session) {
        Ok(()) if failed_at.is_some() => {
          tracing::info!(target: "charliebot_tasks", session_id = %session, "task_recovery_retry_succeeded");
        }
        Ok(()) => {}
        Err(error) => {
          tracing::warn!(target: "charliebot_tasks", session_id = %session, error = %format!("{error:#}"), "task_recovery_marker_write_failed");
        }
      }
    }
  });
}

/// One try of a node's retry: the whole node pass, with the runs this process drives left to it.
async fn retry_attempt(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  failed_at: Option<UtcDateTime>,
) -> anyhow::Result<Attempt> {
  if let Some(failed_at) = failed_at
    && let Some(attempt) = leave_or_wait(adapter, session_id, failed_at).await?
  {
    return Ok(attempt);
  }
  let drives = |candidate: &RunRecord| adapter.drives_run(session_id, &candidate.id);
  let mut counters = PassCounters::default();
  let result = reconcile_node(
    &adapter.features,
    adapter,
    session_id,
    &mut counters,
    Some(&drives),
    Some(&adapter.features.services.startup_stop),
  )
  .await;
  match result {
    Ok(()) => Ok(Attempt::Done),
    Err(error) => {
      let text = format!("{error:#}");
      // A refused call is not repeated.
      if adapter.record_node_failure(session_id, &text)? {
        tracing::error!(target: "charliebot_tasks", session_id, error = %text, "task_recovery_node_failed");
        adapter.clear_failed_node(session_id)?;
        return Ok(Attempt::Left);
      }
      Err(error)
    }
  }
}

/// Why a failed pass is not run now, or None when it is due. The node is left alone when it holds no
/// task node, is closed, or started a run after `failed_at` while every other launched run has ended
/// or is followed: its work then went on by itself.
async fn leave_or_wait(
  adapter: &TaskExecutionAdapter,
  session_id: &str,
  failed_at: UtcDateTime,
) -> anyhow::Result<Option<Attempt>> {
  let store = &adapter.features.store;
  let Some(meta) = store.load_meta(session_id).await? else { return Ok(Some(Attempt::Left)) };
  if store.has_no_task_node(&meta)? {
    return Ok(Some(Attempt::Left));
  }
  let facts = store.node_state(session_id)?;
  if facts.task_state()? != "open" {
    return Ok(Some(Attempt::Left));
  }
  let mut went_on = false;
  let mut unfollowed = false;
  for run in store.list_run_records_sync(session_id)? {
    went_on |= run.started_at.is_some_and(|at| at.into_inner() > failed_at.into_inner());
    unfollowed |= run.pid.is_some()
      && facts.runs.terminal_outcome(&run.id)?.is_none()
      && !adapter.drives_run(session_id, &run.id);
  }
  if went_on && !unfollowed {
    return Ok(Some(Attempt::Left));
  }
  Ok(adapter.drives_session(session_id).then_some(Attempt::Wait))
}

pub(super) async fn wait_for_triggering_run_release(mut is_driven: impl FnMut() -> bool) {
  while is_driven() {
    tokio::time::sleep(DRIVEN_RUN_RELEASE_POLL_INTERVAL).await;
  }
}

/// Run `attempt` until one is [`Attempt::Done`] or [`Attempt::Left`], `interval` apart. With
/// `failed_at` the failure is already logged and the first try waits one interval; without it the
/// first try runs at once and the first error is logged. Later errors are logged at debug.
pub(super) async fn retry_until_settled<F, Fut>(
  interval: Duration,
  session_id: &str,
  run_id: Option<&str>,
  failed_at: Option<UtcDateTime>,
  mut attempt: F,
) -> Attempt
where
  F: FnMut() -> Fut,
  Fut: Future<Output = anyhow::Result<Attempt>>,
{
  let mut reported = failed_at.is_some();
  if reported {
    tokio::time::sleep(interval).await;
  }
  loop {
    match attempt().await {
      Ok(Attempt::Wait) => {}
      Ok(settled) => return settled,
      Err(error) if !reported => {
        reported = true;
        tracing::warn!(
          target: "charliebot_tasks",
          session_id,
          run_id,
          error = %format!("{error:#}"),
          "run_end_landing_retry"
        );
      }
      Err(error) => {
        tracing::debug!(target: "charliebot_tasks", session_id, run_id, error = %format!("{error:#}"), "run_end_landing_retry");
      }
    }
    tokio::time::sleep(interval).await;
  }
}
