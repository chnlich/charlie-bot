//! The landing read of a recovered review run waits until the server is ready.
//!
//! The boot pass replays each review run that ended before the restart, and drains a review whose process ended while
//! the server was down. Either way the landing read asks GitHub for the CI verdict, which can take minutes, and the
//! listener binds only after the boot pass. A landing read before readiness records its run here and returns without
//! touching the run or its landing record, so the run keeps its present state. The run stays unreported, so the next
//! boot records it again: a restart before the read settles loses nothing. Once the server is ready, each recorded run
//! gets the same replay once, with the read.

use std::sync::Arc;

use charliebot_store::run_records::{RunOutcomeKind, RunRecord};

use crate::execution::{DeferredLanding, TaskExecutionAdapter};
use crate::later_run::EndSource;

/// Records a review run whose landing read must wait for readiness, and returns true when the caller must return before
/// the read. Returns false, recording nothing, once the server is ready. A run already recorded is not recorded again.
pub(crate) fn defer_until_ready(adapter: &TaskExecutionAdapter, session_id: &str, run: &RunRecord) -> bool {
  // The readiness check runs under the list's lock: the drain takes the list after readiness, so a run is either
  // recorded before that take or sees readiness and reads now.
  let mut deferred = adapter.recovery.deferred_landings.lock().expect("deferred landing list is not poisoned");
  if adapter.features.services.startup_stop.is_ready() {
    return false;
  }
  if !deferred.iter().any(|landing| landing.session_id == session_id && landing.run.id == run.id) {
    deferred.push(DeferredLanding { session_id: session_id.to_string(), run: run.clone() });
  }
  true
}

/// Replays each recorded review run once the server is ready. The task ends without a replay when startup is stopped
/// before readiness.
pub(crate) fn spawn_drain(adapter: Arc<TaskExecutionAdapter>) {
  tokio::spawn(async move {
    if !adapter.features.services.startup_stop.ready().await {
      return;
    }
    let deferred =
      std::mem::take(&mut *adapter.recovery.deferred_landings.lock().expect("deferred landing list is not poisoned"));
    for landing in deferred {
      if let Err(error) = replay(&adapter, &landing).await {
        tracing::error!(
          target: "charliebot_tasks",
          session_id = %landing.session_id,
          run_id = %landing.run.id,
          error = %format!("{error:#}"),
          "deferred_landing_replay_failed"
        );
      }
    }
  });
}

/// The replay that the boot pass deferred: the same review follow-up, now with its landing read.
async fn replay(adapter: &TaskExecutionAdapter, landing: &DeferredLanding) -> anyhow::Result<()> {
  let Some(meta) = adapter.features.store.load_meta(&landing.session_id).await? else {
    return Ok(());
  };
  adapter
    .after_review_run(
      &meta,
      &landing.run,
      RunOutcomeKind::Success.as_str(),
      None,
      Vec::new(),
      true,
      EndSource::Recovered,
    )
    .await
}
