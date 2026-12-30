//! The stop facts of runs. A stop appends its fact under the control lock. A run that an outside
//! stop ended — a SIGTERM or the host's reboot — stays open to a stop until its continuation
//! exists, so the stop is recorded before the continuation starts, and the continuation check
//! under the control lock sees it.

use charliebot_core::event_types;
use charliebot_core::proc_identity;
use serde_json::Value;

use super::{
  RunFacts, RunOutcomeKind, RunRecord, SIGTERM_EXIT_CODES, ended_by_host_reboot, require_run,
  unwatched_end,
};
use crate::control_events::{self, ACTOR_SYSTEM};
use crate::{ControlGuard, Store, StoreError, StoreResult};

impl Store {
  /// Whether a finished run still takes a stop that keeps its outside-stop continuation from
  /// starting. A user's stop of a finished run that finds this true calls `request_stop`, which
  /// records the stop; a run that is not finished is not continuable here. A run whose finish is still being recorded
  /// has no exit code yet, so it answers true and `request_stop`, which waits for the record, decides.
  pub fn outside_stop_continuable(&self, session_id: &str, run_id: &str) -> StoreResult<bool> {
    let run = require_run(self, session_id, run_id)?;
    let facts = self.node_state(session_id)?;
    match facts.runs.terminal_outcome(run_id)? {
      Some(_) if run.ended_at.is_none() && self.run_finishing(session_id, run_id) => Ok(true),
      Some(outcome) => {
        let runs = self.list_run_records_sync(session_id)?;
        self.outside_stop_continuable_outcome(&run, outcome, &runs)
      }
      None => Ok(false),
    }
  }

  /// Whether a finished run may still get its outside-stop continuation: it failed on a SIGTERM
  /// exit code or on a host reboot's cut, and no retry of it exists yet. A continuation is a retry
  /// of its run, so an existing retry closes the window.
  pub(super) fn outside_stop_continuable_outcome(
    &self,
    run: &RunRecord,
    outcome: RunOutcomeKind,
    runs: &[RunRecord],
  ) -> StoreResult<bool> {
    if outcome != RunOutcomeKind::Failed {
      return Ok(false);
    }
    let sigterm_exit = run.exit_code.is_some_and(|code| SIGTERM_EXIT_CODES.contains(&code));
    if !(sigterm_exit || reboot_cut(run)?) {
      return Ok(false);
    }
    let retried =
      runs.iter().any(|candidate| candidate.retry_of_run_id.as_deref() == Some(run.id.as_str()));
    Ok(!retried)
  }

  /// Append the stop fact of a run while the caller holds the control lock, unless the run already
  /// has one.
  pub(super) async fn write_stop_request_fact_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
    request_id: &str,
    facts: &RunFacts,
  ) -> StoreResult<bool> {
    self.require_control_guard(guard)?;
    if facts.stop_requested(run_id, Some(request_id)) {
      return Ok(true);
    }
    let event_id = self.next_control_event_id()?;
    let event = control_events::build_control_event(
      event_types::RUN_STOP_REQUESTED,
      ACTOR_SYSTEM,
      session_id,
      Some(&event_id),
      None,
      [
        (event_types::REQUEST_ID.to_string(), Value::String(request_id.to_string())),
        (event_types::RUN_ID.to_string(), Value::String(run_id.to_string())),
      ],
    );
    self.append_control_fact(guard, session_id, event).await?;
    self.mark_sidebar_dirty(session_id);
    Ok(true)
  }
}

/// Whether a run's recorded end is a host reboot's cut: an unwatched end on a run launched before
/// the current boot. The boot time is read only for a run whose record already names the unwatched
/// end, so an ordinary failure never pays the `/proc` read.
fn reboot_cut(run: &RunRecord) -> StoreResult<bool> {
  if !unwatched_end(run) || run.started_at.is_none() {
    return Ok(false);
  }
  let boot =
    proc_identity::read_host_boot_time().map_err(|error| StoreError::new(error.to_string()))?;
  Ok(ended_by_host_reboot(run, boot))
}
