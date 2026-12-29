//! A user's stop of the session's running improve loop. The first pass ends the loop's held
//! iterations. The loop then reads as stopped, and the second pass ends each iteration without a
//! process, and each finished iteration that an outside SIGTERM ended while its continuation may
//! still start. A failed pass leaves the loop running until its stop completes, so the user can
//! retry it.

use charliebot_core::config::CharlieBotConfig;
use charliebot_store::run_records::RunRecord;
use charliebot_store::{Store, StoreResult};

use crate::command;
use crate::sequence::improve_child_id;

/// The reason that a user's stop records on each iteration it ends.
const USER_STOP_REASON: &str = "improve loop stopped by the user";

/// Requests the stop of each iteration of the loop's child that `wanted` accepts and that has no
/// process, or that an outside SIGTERM ended and whose continuation may still start. An iteration
/// with a process is left to end on its own.
async fn stop_iterations_without_process(
  store: &Store,
  session_id: &str,
  loop_id: i64,
  wanted: impl Fn(&RunRecord) -> bool,
) -> StoreResult<()> {
  let child_id = improve_child_id(session_id, loop_id);
  for run in store.list_run_records_sync(&child_id)? {
    // A finished iteration that an outside SIGTERM ended keeps its pid, and takes the stop while
    // its continuation may still start.
    let takes_stop = run.pid.is_none() || store.outside_stop_continuable(&child_id, &run.id)?;
    if takes_stop && wanted(&run) {
      store.request_stop(&child_id, &run.id, USER_STOP_REASON).await?;
    }
  }
  Ok(())
}

/// The first pass of a user's stop: each held iteration of the loop's child ends. The held-run pass then releases the
/// loop's wait, and the loop ends as stopped.
pub async fn stop_held_iterations(
  store: &Store,
  session_id: &str,
  loop_id: i64,
) -> StoreResult<()> {
  stop_iterations_without_process(store, session_id, loop_id, |run| run.held_since.is_some()).await
}

/// The second pass of a user's stop, run after the loop reads as stopped: each iteration without a process ends, held or
/// not yet held. An iteration that became held after the first pass would otherwise start under the stopped loop.
pub async fn stop_unlaunched_iterations(
  store: &Store,
  session_id: &str,
  loop_id: i64,
) -> StoreResult<()> {
  stop_iterations_without_process(store, session_id, loop_id, |_| true).await
}

/// The user's stop of the session's running loop. The first pass ends the loop's held iterations, and the loop reads as
/// stopped only after each has its durable stop, so a failed stop leaves the loop running and the user can retry. The
/// second pass then ends each iteration without a process. Returns `false` when no loop runs.
pub async fn stop_user_loop(
  store: &Store,
  cfg: &CharlieBotConfig,
  session_id: &str,
) -> anyhow::Result<bool> {
  let Some(state) = command::find_running_loop(cfg, session_id)? else {
    return Ok(false);
  };
  let loop_id = state.loop_id;
  stop_held_iterations(store, session_id, loop_id).await?;
  command::mark_loop_stopped(cfg, session_id, state)?;
  stop_unlaunched_iterations(store, session_id, loop_id).await?;
  Ok(true)
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind};
  use charliebot_store::write_faults;
  use charliebot_tasks::test_support::recovery_support::{Stack, settle_until};

  use super::*;
  use crate::sequence::improve_child_request_id;

  /// A stop of the loop that meets an iteration whose end is still being recorded waits for the record, and then ends
  /// the continuation that the iteration's SIGTERM exit would start.
  #[tokio::test(flavor = "multi_thread")]
  #[ignore = "integration"]
  async fn a_loop_stop_during_a_finish_stops_the_iterations_continuation() -> anyhow::Result<()> {
    let stack = Stack::start("exit 0").await?;
    let manager = stack.node("manager", None, TaskProfile::Manager, None).await?.id;
    let child =
      stack.node(&improve_child_request_id(1), Some(&manager), TaskProfile::Worker, None).await?.id;
    assert_eq!(child, improve_child_id(&manager, 1));
    stack.queue_run(&child, "round", RunKind::Iteration).await?;
    stack.launch(&child, "round", 4_194_303, "synthetic").await?;
    let store = stack.store();
    let hold = write_faults::hold_append_syncs(store, &store.chat_events_path(&child));
    let finish = tokio::spawn({
      let (features, child) = (Arc::clone(&stack.features), child.clone());
      let outcome = RunOutcome { exit_code: Some(143), ..RunOutcome::new(RunOutcomeKind::Failed) };
      async move { features.store.record_finish(&child, "round", outcome).await }
    });
    settle_until(|| Ok(hold.reached())).await?;
    assert!(store.run_has_terminal_outcome(&child, "round")?);

    let stop = stop_unlaunched_iterations(store, &manager, 1);
    tokio::pin!(stop);
    tokio::select! {
      _ = &mut stop => panic!("the stop answered before the record"),
      waited = settle_until(|| Ok(write_faults::run_lock_waited(store, &child, "round"))) => waited?,
    }
    drop(hold);
    stop.await?;

    finish.await??;
    assert!(store.run_stop_requested(&child, "round")?);
    Ok(())
  }
}
