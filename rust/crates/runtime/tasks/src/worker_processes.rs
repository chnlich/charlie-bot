//! The process stop of a cancelled worker: after its runs stop, the worker's session cgroup is emptied, and the cancel's
//! outcome reports what that stop ended.

use charliebot_core::cgroup::{end_session_processes, session_cgroup_base_dir};
use charliebot_store::{StoreError, StoreResult};

/// End every process left in the worker's session cgroup on the blocking pool, and return how many it signalled. A
/// cgroup that it cannot empty is an error that names the cgroup and the pids left.
pub(crate) async fn end_worker_processes(session_id: &str) -> StoreResult<usize> {
  let base_dir = session_cgroup_base_dir();
  let owned_session = session_id.to_string();
  tokio::task::spawn_blocking(move || end_session_processes(&base_dir, &owned_session))
    .await
    .map_err(|error| StoreError::new(format!("ending the processes of session {session_id} failed: {error}")))?
    .map_err(|error| StoreError::new(error.to_string()))
}

/// The outcome of a worker cancel once its runs, processes and triggers have settled. A process failure is returned
/// first so the caller sees the cgroup and pids that remain, then an identity conflict, then a trigger failure; every
/// error that is not returned is logged.
pub(crate) fn settle_worker_cancel(
  session_id: &str,
  identity: Option<StoreError>,
  processes: StoreResult<usize>,
  triggers: StoreResult<Vec<String>>,
) -> StoreResult<(usize, Vec<String>)> {
  let mut errors = Vec::new();
  let processes = processes.map_err(|error| errors.push(error)).ok();
  errors.extend(identity);
  let triggers = triggers.map_err(|error| errors.push(error)).ok();
  let mut errors = errors.into_iter();
  if let Some(first) = errors.next() {
    for other in errors {
      tracing::warn!(target: "charliebot_tasks", session_id, error = %other, "worker_cancel_error_behind_first");
    }
    return Err(first);
  }
  match (processes, triggers) {
    (Some(processes), Some(triggers)) => Ok((processes, triggers)),
    _ => unreachable!("a worker cancel without an error has both of its outcomes"),
  }
}

#[cfg(test)]
mod tests {
  use super::settle_worker_cancel;
  use charliebot_store::StoreError;

  #[test]
  fn process_failure_is_reported_when_run_identity_also_conflicts() {
    let error = settle_worker_cancel(
      "worker-session",
      Some(StoreError::new("run identity conflict")),
      Err(StoreError::new("/sys/fs/cgroup/worker-session lists pids [1234]")),
      Ok(Vec::new()),
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("/sys/fs/cgroup/worker-session"), "the error names the cgroup: {message}");
    assert!(message.contains("1234"), "the error names the pid left: {message}");
  }
}
