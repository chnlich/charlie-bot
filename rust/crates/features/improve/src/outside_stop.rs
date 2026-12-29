//! An iteration that an outside SIGTERM ends continues once, in the same loop, task, worktree and
//! conversation. The runtime starts the continuation; the loop awaits it here and judges it as the
//! iteration, so the iteration counts once and the loop stays open. A continuation that an outside
//! SIGTERM ends again ends the loop.

use anyhow::Context;
use charliebot_store::RunRecord;
use charliebot_store::run_records::RunOutcomeKind;
use charliebot_tasks::execution::TaskExecutionAdapter;

use crate::launch::Launcher;

/// The reason a loop ends with when an iteration's continuation was stopped from outside again.
pub(crate) const STOPPED_AGAIN_REASON: &str = "the iteration was stopped from outside CharlieBot \
  by SIGTERM, and its continuation was stopped the same way";

/// What an iteration's launch comes to once its outside-stop continuation, when one was started,
/// has settled.
pub(crate) enum Followed {
  /// The run the loop judges and its outcome: the iteration's own run, or its continuation's.
  Judged { run: RunRecord, outcome: String },
  /// The continuation was stopped from outside again.
  StoppedAgain { run: RunRecord },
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
    followed = match launch(launcher, &continuation_id, None).await? {
      Followed::Judged { run, outcome }
        if outcome == RunOutcomeKind::Failed.as_str()
          && TaskExecutionAdapter::ended_by_sigterm(&run) =>
      {
        Followed::StoppedAgain { run }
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
