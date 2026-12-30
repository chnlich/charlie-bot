//! Outside stops: a worker, review or improve run that a signal from outside CharlieBot ends,
//! or that the host's reboot cuts, continues once, in its own task, worktree and conversation.
//! A stop that CharlieBot or a user asked for, the runtime's own signal, and a memory cap end
//! stay final.

use super::model::*;
use crate::later_run::EndSource;
use crate::task_sessions;
use anyhow::Context;
use charliebot_core::config::BackendOption;
use charliebot_core::proc_identity;
use charliebot_core::runtime_signal;
use charliebot_store::control_events;
use charliebot_store::metadata::{SessionMetadata, TaskType};
use charliebot_store::run_records::{self, OutsideStop, RunKind, RunRecord, SIGTERM_EXIT_CODES};
use charliebot_store::{Store, StoreResult};
#[cfg(feature = "test-hooks")]
use std::sync::Arc;

/// The line a run continued after a SIGTERM from outside starts its prompt with.
pub(crate) const CONTINUATION_NOTE: &str = "This run was stopped from outside CharlieBot by \
  SIGTERM before it finished; it continues in the same task, worktree and conversation.";

/// The line a run continued after a host reboot starts its prompt with.
pub(crate) const REBOOT_CONTINUATION_NOTE: &str = "The host rebooted before this run finished; \
  the local processes it started and the files in /tmp are gone, and jobs on other hosts may \
  still run. It continues in the same task, worktree and conversation: check the state first, \
  then continue the work.";

/// The input a continued run gets when its stopped run claimed no chat events: the resumed
/// conversation already holds the stopped run's launch prompt, so the input only says to continue.
pub(crate) const CONTINUATION_INPUT: &str =
  "Continue the work this run was doing when it was stopped.";

/// The summary a parent's failure report carries when a continued run is stopped from outside
/// again, naming the cause of the first stop and of the second.
pub(crate) fn second_stop_summary(first: OutsideStop, again: OutsideStop) -> String {
  fn cause(stop: OutsideStop) -> &'static str {
    match stop {
      OutsideStop::Sigterm => "stopped from outside CharlieBot by SIGTERM",
      OutsideStop::Reboot => "cut by a host reboot",
    }
  }
  format!(
    "the run {}; one continuation was tried, and the continued run was {} again",
    cause(first),
    cause(again)
  )
}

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

/// The outside end a finished run's record names: a SIGTERM exit code, or an unwatched end on a
/// run launched before the current boot. `None` for every other record. A record cannot tell a
/// requested stop from an outside SIGTERM, so callers read it only where an outside stop is
/// already established.
pub(crate) fn recorded_outside_stop(run: &RunRecord) -> Option<OutsideStop> {
  if run.exit_code.is_some_and(|code| SIGTERM_EXIT_CODES.contains(&code)) {
    return Some(OutsideStop::Sigterm);
  }
  if !run_records::unwatched_end(run) {
    return None;
  }
  let boot = proc_identity::read_host_boot_time().ok()?;
  run_records::ended_by_host_reboot(run, boot).then_some(OutsideStop::Reboot)
}

/// The reboot cut that a finished continuation's record proves, for a replay that reports its end: the
/// report then names the reboot, as the drain's end does. A record's SIGTERM exit code proves no
/// outside stop, and a run with a stop request keeps its plain report.
pub(crate) fn replayed_reboot_cut(
  store: &Store,
  session_id: &str,
  run: &RunRecord,
) -> StoreResult<Option<OutsideStop>> {
  if !is_continuation(session_id, run)
    || recorded_outside_stop(run) != Some(OutsideStop::Reboot)
    || store.run_stop_requested(session_id, &run.id)?
  {
    return Ok(None);
  }
  Ok(Some(OutsideStop::Reboot))
}

/// The note a continuation's prompt starts with: the cause the stopped run's record names. A
/// record that names no outside end gets the SIGTERM note.
pub(crate) fn continuation_note(
  store: &Store,
  session_id: &str,
  run: &RunRecord,
) -> anyhow::Result<&'static str> {
  let stopped = match run.retry_of_run_id.as_deref() {
    Some(stopped) => store.read_run_sync(session_id, stopped)?,
    None => None,
  };
  Ok(match stopped.as_ref().and_then(recorded_outside_stop) {
    Some(OutsideStop::Reboot) => REBOOT_CONTINUATION_NOTE,
    _ => CONTINUATION_NOTE,
  })
}

/// The outside end the run that `continuation` continues names, for a report that states both
/// causes. `None` when the stopped run's record is gone or names no outside end.
pub(crate) fn continued_stop(
  store: &Store,
  session_id: &str,
  continuation: &RunRecord,
) -> anyhow::Result<Option<OutsideStop>> {
  let Some(stopped) = continuation.retry_of_run_id.as_deref() else { return Ok(None) };
  let Some(record) = store.read_run_sync(session_id, stopped)? else { return Ok(None) };
  Ok(recorded_outside_stop(&record))
}

/// Whether a run's recorded end is a host reboot's cut through a recovery pass: the process ended
/// while no server watched it, the run launched before the current boot, and the end came from a
/// drain. A run without a launch time is not a reboot's.
fn ended_from_reboot(run: &RunRecord, source: EndSource) -> anyhow::Result<Option<OutsideStop>> {
  if source != EndSource::Recovered || !run_records::unwatched_end(run) || run.started_at.is_none()
  {
    return Ok(None);
  }
  let boot =
    proc_identity::read_host_boot_time().context("reading the host boot time for a drained run")?;
  Ok(run_records::ended_by_host_reboot(run, boot).then_some(OutsideStop::Reboot))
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

  /// The outside end a finished worker run's process took, when it took one: a SIGTERM from
  /// outside (see `ended_from_outside`) or the host's reboot cutting the run's process unseen
  /// (see `ended_from_reboot`). `fresh` is the run's record as the finish wrote it; `run` predates
  /// the finish.
  pub(super) async fn outside_end(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    exit_code: i32,
    source: EndSource,
    fresh: &RunRecord,
  ) -> anyhow::Result<Option<OutsideStop>> {
    if self.ended_from_outside(meta, run, option, exit_code).await? {
      return Ok(Some(OutsideStop::Sigterm));
    }
    ended_from_reboot(fresh, source)
  }

  /// Whether a reboot-cut run still owes its continuation: its end is open in this process and no
  /// retry of it in `runs` exists yet. A drain's follow writes the finish before it starts the
  /// continuation, so in that window dispatch starts no run that would share the worktree with the
  /// continuation.
  pub(crate) fn owes_reboot_continuation(
    &self,
    session_id: &str,
    run: &RunRecord,
    runs: &[RunRecord],
  ) -> StoreResult<bool> {
    if !self.run_end_open(session_id, &run.id)
      || is_continuation(session_id, run)
      || recorded_outside_stop(run) != Some(OutsideStop::Reboot)
      || runs.iter().any(|retry| retry.retry_of_run_id.as_deref() == Some(run.id.as_str()))
      || self.features.store.run_stop_requested(session_id, &run.id)?
    {
      return Ok(false);
    }
    Ok(match &run.sequence_ref {
      Some(sequence) => self
        .owning_controller(&sequence.kind)
        .is_some_and(|controller| controller.continues_outside_stop()),
      None => true,
    })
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
    // `request_stop` records a stop for a continuable finished run until its retry exists, so a
    // stop recorded before this lock is seen here, and a stop after it is refused while the
    // continuation is the running run. A retry that an operator registered before this lock is the
    // run's one retry, so the continuation starts none beside it.
    let _run_lists = self.features.store.hold_session_run_lists(session_id);
    // Warm the run listing outside the lock; the in-lock read answers from the held listing.
    let _ = self.features.store.list_run_records_sync(session_id)?;
    let guard = self.features.store.control_lock_with_facts(&[session_id]).await?;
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
    // A reboot's cut leaves inputs that arrived while the server was down, such as a trigger's,
    // pending. A work run's continuation takes them, so no second run starts to deliver them. A
    // sequence run keeps its owner's launch text, and a review or check run takes no task input.
    if run.kind == RunKind::Work
      && run.sequence_ref.is_none()
      && recorded_outside_stop(run) == Some(OutsideStop::Reboot)
    {
      self.dispatch.claim_input_batch_locked(&guard, session_id, &retry.id, None)?;
    }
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
  /// Whether an end of the run is open in this process.
  pub fn run_end_open_for_test(&self, session_id: &str, run_id: &str) -> bool {
    self.run_end_open(session_id, run_id)
  }

  /// Arms the gate of one run's end at `point`. The end waits at the gate until the test notifies
  /// `released`. `ReplayBeforeFacts` takes the session id in place of a run id.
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
  pub(crate) async fn pause_at_run_end_for_test(&self, run_id: &str, point: RunEndPoint) {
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
  use crate::execution::support::worker_run_record;
  use crate::later_run::EndSource;
  use charliebot_store::metadata::UtcDateTime;

  /// The boot instant the reboot tests pin: far in the past, so a run record a test builds with a
  /// recent or no launch time keeps its ordinary verdict.
  const TEST_BOOT: &str = "2020-01-01T00:00:00Z";
  /// A launch time before `TEST_BOOT`: the reboot's.
  const PRE_BOOT: &str = "2019-06-01T00:00:00Z";

  fn pin_boot() {
    proc_identity::set_host_boot_time_override(
      UtcDateTime::parse(TEST_BOOT).expect("the pinned boot parses").into_inner(),
    );
  }

  fn run_with(started_at: Option<&str>, exit_code: Option<i32>, error: Option<&str>) -> RunRecord {
    let mut run = worker_run_record("session-a", "run-1", "fake", None);
    run.started_at = started_at.map(|at| UtcDateTime::parse(at).expect("the launch time parses"));
    run.exit_code = exit_code;
    run.error = error.map(str::to_string);
    run
  }

  #[test]
  fn the_second_stop_summary_names_both_causes() {
    let mixed = second_stop_summary(OutsideStop::Sigterm, OutsideStop::Reboot);
    assert!(mixed.contains("SIGTERM") && mixed.contains("reboot"), "{mixed}");
    let reboot = second_stop_summary(OutsideStop::Reboot, OutsideStop::Reboot);
    assert!(reboot.contains("reboot") && !reboot.contains("SIGTERM"), "{reboot}");
    let sigterm = second_stop_summary(OutsideStop::Sigterm, OutsideStop::Sigterm);
    assert!(sigterm.contains("SIGTERM") && !sigterm.contains("reboot"), "{sigterm}");
  }

  #[test]
  fn a_recorded_outside_stop_names_sigterm_or_a_reboot_cut() {
    pin_boot();
    let sigterm = run_with(Some(PRE_BOOT), Some(143), None);
    assert_eq!(recorded_outside_stop(&sigterm), Some(OutsideStop::Sigterm));

    let unwatched = format!("{}, so its exit status is unknown", run_records::UNWATCHED_END);
    let cut = run_with(Some(PRE_BOOT), Some(-1), Some(&unwatched));
    assert_eq!(recorded_outside_stop(&cut), Some(OutsideStop::Reboot));

    let after_boot = run_with(Some("2021-01-01T00:00:00Z"), Some(-1), Some(&unwatched));
    assert_eq!(recorded_outside_stop(&after_boot), None, "a launch after the boot is no reboot's");

    let no_launch = run_with(None, Some(-1), Some(&unwatched));
    assert_eq!(recorded_outside_stop(&no_launch), None, "no launch time is no reboot's");

    let seen = run_with(Some(PRE_BOOT), Some(1), Some("the agent failed"));
    assert_eq!(recorded_outside_stop(&seen), None, "a seen end is no outside stop");
  }

  #[test]
  fn a_drained_end_is_a_reboot_only_when_recovered_and_unwatched_before_the_boot() {
    pin_boot();
    let unwatched = format!("{}, so its exit status is unknown", run_records::UNWATCHED_END);
    let cut = run_with(Some(PRE_BOOT), Some(-1), Some(&unwatched));

    assert_eq!(ended_from_reboot(&cut, EndSource::Recovered).unwrap(), Some(OutsideStop::Reboot));
    assert_eq!(
      ended_from_reboot(&cut, EndSource::Observed).unwrap(),
      None,
      "an observed end is no drain's"
    );
    let seen_end = run_with(Some(PRE_BOOT), Some(0), None);
    assert_eq!(ended_from_reboot(&seen_end, EndSource::Recovered).unwrap(), None);
    let no_launch = run_with(None, Some(-1), Some(&unwatched));
    assert_eq!(ended_from_reboot(&no_launch, EndSource::Recovered).unwrap(), None);
  }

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
