//! Outside stops: a worker, review or improve run that a signal from outside CharlieBot ends
//! continues once, in its own task, worktree and conversation. A stop that CharlieBot or a user
//! asked for, the runtime's own signal, and a memory cap end stay final.

use super::model::*;
use crate::task_sessions;
use anyhow::Context;
use charliebot_core::config::BackendOption;
use charliebot_core::runtime_signal;
use charliebot_store::control_events;
use charliebot_store::metadata::{SessionMetadata, TaskType};
use charliebot_store::run_records::{self, RunRecord, SIGTERM_EXIT_CODES};
#[cfg(feature = "test-hooks")]
use std::sync::Arc;

/// The line a continued run's prompt starts with.
pub(crate) const CONTINUATION_NOTE: &str = "This run was stopped from outside CharlieBot by \
  SIGTERM before it finished; it continues in the same task, worktree and conversation.";

/// The input a continued run gets when its stopped run claimed no chat events: the resumed
/// conversation already holds the stopped run's launch prompt, so the input only says to continue.
pub(crate) const CONTINUATION_INPUT: &str =
  "Continue the work this run was doing when it was stopped.";

/// The summary a parent's failure report carries when a continued run is stopped from outside
/// again.
pub(crate) const SECOND_STOP_SUMMARY: &str = "stopped from outside CharlieBot by SIGTERM; one \
  continuation was tried, and the continued run was stopped from outside by SIGTERM again";

/// Whether a run's process end is an outside stop: it ended by SIGTERM, the runtime sent it no
/// signal, no stop was requested for the run, and the agent did not finish its own turn with a
/// result.
pub(crate) fn is_outside_stop(
  exit_code: i32,
  ended_by_runtime: bool,
  stop_requested: bool,
  agent_finished: bool,
) -> bool {
  SIGTERM_EXIT_CODES.contains(&exit_code) && !ended_by_runtime && !stop_requested && !agent_finished
}

/// The request id that names the one continuation of a stopped run.
fn request_id(session_id: &str, run_id: &str) -> String {
  control_events::stable_run_id(session_id, &format!("outside-stop:{run_id}"))
}

/// The stored id of the continuation run of a stopped run. Its record names the stopped run in
/// `retry_of_run_id`.
fn continuation_id(session_id: &str, run_id: &str) -> String {
  control_events::stable_run_id(session_id, &request_id(session_id, run_id))
}

/// Whether a run is the continuation of an outside stop. Such a run is never continued again.
pub(crate) fn is_continuation(session_id: &str, run: &RunRecord) -> bool {
  run
    .retry_of_run_id
    .as_deref()
    .is_some_and(|stopped| run.id == continuation_id(session_id, stopped))
}

impl TaskExecutionAdapter {
  /// The id of the continuation that an outside stop starts for a stopped run. That run exists
  /// only once the stop continued it.
  pub fn outside_stop_continuation_id(session_id: &str, run_id: &str) -> String {
    continuation_id(session_id, run_id)
  }

  /// Whether a run's process ended on a SIGTERM exit code, whoever sent the signal.
  pub fn ended_by_sigterm(run: &RunRecord) -> bool {
    run.exit_code.is_some_and(|code| SIGTERM_EXIT_CODES.contains(&code))
  }

  /// Whether a run's process end is an outside stop (see `is_outside_stop`). The runtime's
  /// SIGTERMs come from the shared record of CharlieBot's signals; the stops it asked for come
  /// from the run's events, and the raw log says whether the agent finished its turn.
  pub(super) async fn ended_from_outside(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    exit_code: i32,
  ) -> anyhow::Result<bool> {
    // The caller's `run` predates the spawn that recorded the pid, so the pid comes from the
    // stored record.
    let pid = self.features.store.read_run_sync(&meta.id, &run.id)?.and_then(|stored| stored.pid);
    let ended_by_runtime = pid.is_some_and(runtime_signal::take_sigterm);
    if !SIGTERM_EXIT_CODES.contains(&exit_code) || ended_by_runtime {
      return Ok(false);
    }
    let facts = self.features.store.load_all_facts(&meta.id)?;
    let stop_requested = run_records::stop_requested_in_events(&facts, &run.id, None);
    let run_dir = self.features.store.run_dir(&meta.id, &run.id);
    let raw_path = run_dir.join(run_records::RAW_LOG_NAME);
    let agent_finished = if raw_path.is_file() {
      let translate =
        crate::native_session::fresh_translate(&self.features, option, Some(&run_dir));
      let (_, result, _) =
        charliebot_agents::transport::recovery::scan_result_exit(&raw_path, translate)?;
      result.is_some()
    } else {
      false
    };
    Ok(is_outside_stop(exit_code, ended_by_runtime, stop_requested, agent_finished))
  }

  /// Continue a run that an outside stop ended, as one retry run in the same task, worktree and
  /// conversation. Returns false when the run stays stopped: a run that is itself a continuation,
  /// a cold read, whose retries its own chain owns, a run with a stop recorded or a retry already,
  /// or a closed task.
  pub(super) async fn continue_outside_stop(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<bool> {
    let session_id = meta.id.as_str();
    if is_continuation(session_id, run)
      || meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::ColdRead))
    {
      return Ok(false);
    }
    let cfg = self.features.config.get()?;
    // The stop check, the open check, the retry check and the retry share one control lock.
    // `request_stop` records a stop for a SIGTERM-ended run until its retry exists, so a stop
    // recorded before this lock is seen here, and a stop after it is refused while the continuation
    // is the running run. A retry that an operator registered before this lock is the run's one
    // retry, so the continuation starts none beside it.
    let _run_lists = self.features.store.hold_session_run_lists(session_id);
    // Warm the node fold and the run listing outside the lock; the in-lock reads answer from the
    // warm caches.
    let _ = self.features.store.node_state(session_id)?;
    let _ = self.features.store.list_run_records_sync(session_id)?;
    let guard = self.features.store.control_lock().await;
    if self.features.store.run_stop_requested(session_id, &run.id)?
      || self.features.store.task_state(session_id)? != "open"
      || self
        .features
        .store
        .list_run_records_sync(session_id)?
        .iter()
        .any(|candidate| candidate.retry_of_run_id.as_deref() == Some(run.id.as_str()))
    {
      guard.release().await?;
      return Ok(false);
    }
    // A sequence run's continuation carries the prompt its owner composed for the stopped run;
    // a work run's continuation resumes its conversation with no prompt of its own. The prompt is
    // read before the retry exists, so a run with no prompt leaves no continuation record behind.
    let launch_text = match &run.sequence_ref {
      Some(_) => Some(self.held_launch_text(session_id, &run.id)?.with_context(|| {
        format!(
          "sequence run {} persisted no launch text \
               to continue with",
          run.id
        )
      })?),
      None => None,
    };
    let retry = task_sessions::create_retry_locked(
      &guard,
      &self.features.store,
      &cfg,
      session_id,
      &request_id(session_id, &run.id),
      &run.id,
      None,
      Some(run.input_event_ids.clone()),
    )
    .await?;
    guard.release().await?;
    tracing::warn!(
      target: "charliebot_tasks",
      session_id,
      run_id = %run.id,
      continuation_run_id = %retry.id,
      "outside_stop_continuation"
    );
    self.claim_launch(session_id, &retry.id, launch_text, None);
    Ok(true)
  }
}

#[cfg(feature = "test-hooks")]
impl TaskExecutionAdapter {
  /// Arms the gate of one run's end at `point`. The end waits at the gate until the test notifies
  /// `released`.
  pub fn hold_run_end_for_test(&self, run_id: &str, point: RunEndPoint) -> Arc<RunEndGate> {
    let gate = Arc::new(RunEndGate::default());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .end_gates
      .insert((run_id.to_string(), point), gate.clone());
    gate
  }

  /// Waits at the gate armed for `run_id` at `point`, when one is armed; the gate is used once.
  pub(super) async fn pause_at_run_end_for_test(&self, run_id: &str, point: RunEndPoint) {
    let gate = self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .end_gates
      .remove(&(run_id.to_string(), point));
    if let Some(gate) = gate {
      gate.reached.notify_one();
      gate.released.notified().await;
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_sigterm_end_with_no_request_and_no_result_is_an_outside_stop() {
    assert!(is_outside_stop(143, false, false, false));
    assert!(is_outside_stop(-15, false, false, false));
  }

  #[test]
  fn a_runtime_signal_a_requested_stop_a_finished_turn_or_another_code_is_not_an_outside_stop() {
    assert!(!is_outside_stop(143, true, false, false), "a runtime signal is the runtime's stop");
    assert!(!is_outside_stop(-15, false, true, false), "a requested stop stays final");
    assert!(
      !is_outside_stop(143, false, false, true),
      "a turn the agent finished is not cut short"
    );
    assert!(!is_outside_stop(-9, false, false, false), "a memory-cap kill is SIGKILL, not SIGTERM");
    assert!(!is_outside_stop(1, false, false, false));
    assert!(!is_outside_stop(0, false, false, false));
  }

  #[test]
  fn the_continuation_id_is_stable_and_names_its_stopped_run() {
    let id = continuation_id("session-a", "run-1");
    assert_eq!(id, continuation_id("session-a", "run-1"));
    assert_ne!(id, continuation_id("session-a", "run-2"));
    assert_ne!(id, control_events::stable_run_id("session-a", "run-1"));
  }
}
