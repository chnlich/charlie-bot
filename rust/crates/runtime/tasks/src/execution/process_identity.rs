//! The process identity of a worker run: the spawn callback that records each process the run launches, and the end
//! handling's termination of the newest such process.
//!
//! A fresh launch and a re-attached run spawn their processes through the same callback, so the run record always holds
//! the identity of the process that runs now. A re-attached run replaces its first process only when it launches a
//! relay or a continuation, and that launch is recorded here like any other.

use std::sync::Arc;

use anyhow::anyhow;
use charliebot_agents::runs::run_alive_probe;
use charliebot_agents::transport::identity::{self, ProcessIdentity};
use charliebot_agents::transport::kill::kill_owned_group_escalating_for_identity;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::{ThreadMetadata, UtcDateTime};
use charliebot_store::read_set;
use futures_util::future::BoxFuture;

use crate::dispatch::note_run_liveness;
use crate::worker::SpawnedFn;

/// The spawn callback of a worker run: each process the run spawns is recorded as the run's newest launch, and the
/// run's liveness is refreshed from that record.
pub(super) fn record_spawned_process(
  features: Arc<FeatureContext>,
  session_id: String,
  run_id: String,
) -> SpawnedFn {
  Arc::new(move |thread: ThreadMetadata| {
    let features = Arc::clone(&features);
    let session_id = session_id.clone();
    let run_id = run_id.clone();
    Box::pin(async move {
      let pid_start = thread
        .pid_start
        .as_deref()
        .ok_or_else(|| anyhow!("run {run_id} spawned without a pinned pid_start"))?;
      let pid = thread.pid.ok_or_else(|| anyhow!("run {run_id} spawned without a pid"))?;
      let run = features.store.record_launch(&session_id, &run_id, pid, pid_start).await?;
      note_run_liveness(&features.store, &session_id, &run).await;
      // The agent has started: a release during its run is no part of the start.
      read_set::end();
      Ok(())
    }) as BoxFuture<'static, anyhow::Result<()>>
  })
}

/// Terminates the run's newest persisted process when it is still alive. The identity is read from the store, so a
/// process a relay started replaces the process the re-attach began with. A failed kill is logged, not returned: the
/// run's end handling still runs.
pub(super) async fn terminate_latest_process(
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<()> {
  let run = features
    .store
    .read_run_sync(session_id, run_id)?
    .ok_or_else(|| anyhow!("run {run_id} lost its record while its process was terminated"))?;
  let Some(pid) = run.pid else { return Ok(()) };
  let boot = identity::read_host_boot_time()?;
  let is_alive = run_alive_probe(
    run.pid,
    run.pid_start.clone(),
    run.started_at.map(UtcDateTime::into_inner),
    boot,
  );
  let process = ProcessIdentity { pid, pid_start: run.pid_start.clone() };
  let home = features.config.get()?.charliebot_home.clone();
  if let Err(error) = kill_owned_group_escalating_for_identity(&process, &home, is_alive).await {
    tracing::error!(
      target: "charliebot_tasks",
      session_id,
      run_id,
      error = %error,
      "worker_resume_termination_failed"
    );
  }
  Ok(())
}
