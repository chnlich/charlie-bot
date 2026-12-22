//! The process stop of a cancelled worker: after its runs stop, the worker's session cgroup is emptied, and the cancel's
//! outcome reports what that stop ended.

use std::path::Path;

use charliebot_core::cgroup::{end_session_processes, session_cgroup_base_dir};
use charliebot_store::{StoreError, StoreResult};

/// End every process left in the worker's session cgroup on the blocking pool, and return how many it signalled. A
/// process that another home owns is left running. A cgroup that it cannot empty is an error that names the cgroup and
/// the pids left.
pub(crate) async fn end_worker_processes(session_id: &str, home: &Path) -> StoreResult<usize> {
  let base_dir = session_cgroup_base_dir();
  let owned_session = session_id.to_string();
  let owned_home = home.to_path_buf();
  tokio::task::spawn_blocking(move || end_session_processes(&base_dir, &owned_session, &owned_home))
    .await
    .map_err(|error| {
      StoreError::new(format!("ending the processes of session {session_id} failed: {error}"))
    })?
    .map_err(|error| StoreError::new(error.to_string()))
}

/// What a worker cancel reports once its runs, processes and triggers have settled. `failures` holds one line for each
/// step that could not finish, and `stopped_processes` is None when the cgroup could not be emptied, since the count of
/// the processes signalled is then unknown.
pub(crate) struct CancelSettlement {
  pub(crate) stopped_processes: Option<usize>,
  pub(crate) cancelled_triggers: Vec<String>,
  pub(crate) failures: Vec<String>,
}

/// Settles a worker cancel after its close is recorded. The process stop's error and the trigger failures join the
/// failures the earlier steps collected, and each failure is logged once. Nothing is returned as an error: the close is
/// already durable, so the answer reports it with the failures. The trigger owner's outcome comes in as its two lists,
/// so this module does not depend on the completion module that calls it.
pub(crate) fn settle_worker_cancel(
  session_id: &str,
  mut failures: Vec<String>,
  processes: StoreResult<usize>,
  cancelled_triggers: Vec<String>,
  trigger_failures: Vec<String>,
) -> CancelSettlement {
  let stopped_processes = match processes {
    Ok(count) => Some(count),
    Err(error) => {
      failures.push(error.to_string());
      None
    }
  };
  failures.extend(trigger_failures);
  for failure in &failures {
    tracing::warn!(target: "charliebot_tasks", session_id, failure = %failure, "worker_cancel_failed");
  }
  CancelSettlement { stopped_processes, cancelled_triggers, failures }
}

#[cfg(test)]
mod tests {
  use super::settle_worker_cancel;
  use charliebot_store::StoreError;

  #[test]
  fn process_failure_is_reported_with_the_run_conflict_it_follows() {
    let settled = settle_worker_cancel(
      "worker-session",
      vec!["run run-1 could not be stopped: run identity conflict".to_string()],
      Err(StoreError::new("/sys/fs/cgroup/worker-session lists pids [1234]")),
      Vec::new(),
      Vec::new(),
    );

    assert_eq!(
      settled.stopped_processes, None,
      "an emptied-cgroup count is unknown after a failed stop"
    );
    assert_eq!(
      settled.failures.len(),
      2,
      "both the run conflict and the process failure are reported"
    );
    let message = settled.failures.join("\n");
    assert!(
      message.contains("run identity conflict"),
      "the answer names the run conflict: {message}"
    );
    assert!(
      message.contains("/sys/fs/cgroup/worker-session"),
      "the answer names the cgroup: {message}"
    );
    assert!(message.contains("1234"), "the answer names the pid left: {message}");
  }
}
