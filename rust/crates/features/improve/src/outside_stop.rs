//! An iteration that an outside stop ends — a SIGTERM from outside CharlieBot or the host's
//! reboot — continues once, in the same loop, task, worktree and conversation. The runtime starts
//! the continuation; the loop awaits it here and judges it as the iteration, so the iteration
//! counts once and the loop stays open. A continuation that an outside stop ends again ends the
//! loop.

use anyhow::Context;
use charliebot_store::RunRecord;
use charliebot_store::run_records::{OutsideStop, RunOutcomeKind, recorded_outside_stop};
use charliebot_tasks::execution::TaskExecutionAdapter;

use crate::launch::Launcher;

/// The reason a loop ends with when an iteration's continuation was stopped from outside again,
/// naming the cause of the first stop and of the second.
pub(crate) fn stopped_again_reason(first: OutsideStop, again: OutsideStop) -> String {
  format!("the iteration was {}; its continuation was {} again", first.cause(), again.cause())
}

/// What an iteration's launch comes to once its outside-stop continuation, when one was started,
/// has settled.
pub(crate) enum Followed {
  /// The run the loop judges and its outcome: the iteration's own run, or its continuation's.
  Judged { run: RunRecord, outcome: String },
  /// The continuation was stopped from outside again; `first` and `again` name each stop's cause.
  StoppedAgain { run: RunRecord, first: OutsideStop, again: OutsideStop },
  /// A launch was withheld before a process started.
  Withheld { run_id: String, reason: String },
  /// No backend member can take the iteration's next run.
  Exhausted { reason: String },
}

/// Launches `run`, or follows it when it was launched before, and then the continuation of a run that
/// an outside stop ended. `None` when a stop of the loop came before the process started.
///
/// The loop's stop lists the runs before this check, so a run registered after that pass ends here,
/// unlaunched.
pub(crate) async fn settle(
  launcher: &Launcher<'_>,
  run: &RunRecord,
  prompt: &str,
) -> anyhow::Result<Option<Followed>> {
  let Launcher { spec, tree, .. } = *launcher;
  if run.pid.is_none()
    && tree.terminal_outcome_of(spec.child_id, &run.id).await?.is_none()
    && launcher.stopped()?
  {
    return Ok(None);
  }
  let mut followed = launch(launcher, &run.id, Some(prompt)).await?;
  let continuation_id = TaskExecutionAdapter::outside_stop_continuation_id(spec.child_id, &run.id);
  if matches!(followed, Followed::Judged { .. })
    && tree.read_run_sync(spec.child_id, &continuation_id)?.is_some()
  {
    let first = match &followed {
      Followed::Judged { run, .. } => recorded_outside_stop(run),
      _ => None,
    };
    followed = match launch(launcher, &continuation_id, None).await? {
      Followed::Judged { run, outcome } if outcome == RunOutcomeKind::Failed.as_str() => {
        match recorded_outside_stop(&run) {
          Some(again) => Followed::StoppedAgain { run, first: first.unwrap_or(again), again },
          None => Followed::Judged { run, outcome },
        }
      }
      settled => settled,
    };
  }
  // A stop of the loop releases a run that never started.
  if matches!(followed, Followed::Withheld { .. }) && launcher.stopped()? {
    return Ok(None);
  }
  Ok(Some(followed))
}

/// Launches one run and awaits its end. A run that was launched before is awaited, never relaunched.
async fn launch(
  launcher: &Launcher<'_>,
  run_id: &str,
  prompt: Option<&str>,
) -> anyhow::Result<Followed> {
  let Launcher { spec, tree, executor, .. } = *launcher;
  let settlement = executor.launch_and_settle(spec.child_id, run_id, prompt).await?;
  if let Some(reason) = settlement.withheld {
    return Ok(Followed::Withheld { run_id: run_id.to_string(), reason });
  }
  let outcome = settlement.outcome.context("the iteration's launch settled with no outcome")?;
  let run = tree
    .read_run_sync(spec.child_id, run_id)?
    .context("the iteration run disappeared after its launch settled")?;
  Ok(Followed::Judged { run, outcome })
}
