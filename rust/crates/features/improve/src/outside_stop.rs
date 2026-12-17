//! An iteration that an outside SIGTERM ends continues once, in the same loop, task, worktree and
//! conversation. The runtime starts the continuation; the loop awaits it here and judges it as the
//! iteration, so the iteration counts once and the loop stays open. A continuation that an outside
//! SIGTERM ends again ends the loop.

use anyhow::Context;
use charliebot_services::sequence::{SequenceExecutor, SequenceTree};
use charliebot_store::RunRecord;
use charliebot_store::run_records::RunOutcomeKind;
use charliebot_tasks::execution::TaskExecutionAdapter;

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
  /// The continuation's launch was withheld before a process started.
  Withheld { run_id: String, reason: String },
}

/// Awaits the continuation of an iteration that an outside stop ended, when one was started.
/// Without a continuation the iteration's own run and outcome stand.
pub(crate) async fn follow_continuation(
  executor: &dyn SequenceExecutor,
  tree: &dyn SequenceTree,
  child_id: &str,
  run: RunRecord,
  outcome: String,
) -> anyhow::Result<Followed> {
  let continuation_id = TaskExecutionAdapter::outside_stop_continuation_id(child_id, &run.id);
  if tree.read_run_sync(child_id, &continuation_id)?.is_none() {
    return Ok(Followed::Judged { run, outcome });
  }
  let settlement = executor.launch_and_settle(child_id, &continuation_id, None).await?;
  if let Some(reason) = settlement.withheld {
    return Ok(Followed::Withheld { run_id: continuation_id, reason });
  }
  let outcome = settlement.outcome.context("the continuation's launch settled with no outcome")?;
  let continued = tree
    .read_run_sync(child_id, &continuation_id)?
    .context("the continuation run disappeared after its launch settled")?;
  if outcome == RunOutcomeKind::Failed.as_str()
    && TaskExecutionAdapter::ended_by_sigterm(&continued)
  {
    return Ok(Followed::StoppedAgain { run: continued });
  }
  Ok(Followed::Judged { run: continued, outcome })
}
