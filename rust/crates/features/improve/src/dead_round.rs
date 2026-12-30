//! A dead round: one that failed without a single tool call. The loop does not spend its remaining rounds on it.

use charliebot_agents::slot_selector::{Choice, SelectionContext, SlotSelector};
use charliebot_core::event_types::{ASSISTANT, FILE_WRITE, TOOL_USE};
use charliebot_services::sequence::SequenceTree;
use charliebot_store::aggregator::run_tool_call_count;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_event_scan::visit_events_from_end;
use charliebot_store::run_records::{self, RUN_EVENTS_NAME, RunOutcomeKind, RunRecord};
use charliebot_tasks::execution::TaskExecutionAdapter;
use serde_json::Value;

/// Whether the failed round `run` did nothing. A user stop or a restart ends a run `interrupted`, and an outside
/// stop — a SIGTERM or the host's reboot — is not the run's own failure, so none of those is a dead round. Neither
/// is a continuation, which follows an outside stop (`run` is not `run_id`), nor a run that an earlier server
/// launched (`registered` has a pid) and may have died with that server.
pub(crate) fn is_dead_round(
  tree: &dyn SequenceTree,
  child_id: &str,
  run: &RunRecord,
  outcome: &str,
  registered: Option<&RunRecord>,
  run_id: &str,
) -> anyhow::Result<bool> {
  let restarted = registered.is_some_and(|earlier| earlier.pid.is_some());
  if restarted
    || run.id != run_id
    || outcome != RunOutcomeKind::Failed.as_str()
    || TaskExecutionAdapter::ended_by_sigterm(run)
    || reboot_cut(run)
  {
    return Ok(false);
  }
  let events_path = tree.run_dir(child_id, &run.id).join(RUN_EVENTS_NAME);
  // A missing log has no events. Codex reports a file edit as `file_write`, with no tool call event beside it.
  let (call, _) =
    visit_events_from_end(&events_path, &[ASSISTANT, TOOL_USE, FILE_WRITE], |event| {
      (event.get("type").and_then(Value::as_str) == Some(FILE_WRITE)
        || run_tool_call_count(&[&event]) > 0)
        .then_some(())
    })?;
  Ok(call.is_none())
}

/// Whether the run's recorded end is a host reboot's cut: an unwatched end on a run launched before the current
/// boot.
fn reboot_cut(run: &RunRecord) -> bool {
  if !run_records::unwatched_end(run) {
    return false;
  }
  charliebot_core::proc_identity::read_host_boot_time()
    .map(|boot| run_records::ended_by_host_reboot(run, boot))
    .unwrap_or(false)
}

/// What the current round's attempts have used up.
#[derive(Default)]
pub(crate) struct RoundAttempts {
  /// The members the round left, which its other attempts keep off.
  pub left: Vec<String>,
  /// Whether an attempt of the round was dead.
  died: bool,
}

impl RoundAttempts {
  /// The member that runs a dead round again: the pool's next selectable one, for the round's first dead attempt only.
  /// `None` ends the loop, as it does without a pool.
  pub fn retry_member(
    &mut self,
    selector: &SlotSelector<'_>,
    pool_id: Option<&str>,
    died_on: &str,
  ) -> anyhow::Result<Option<Choice>> {
    let Some(pool_id) = pool_id.filter(|_| !self.died) else { return Ok(None) };
    self.died = true;
    self.left.push(died_on.to_string());
    let context = SelectionContext::new(UtcDateTime::now()).excluding(&self.left);
    Ok(selector.select(pool_id, &context)?.choice)
  }
}

/// The reason a loop ends with on a dead round.
pub(crate) fn dead_round_reason(iteration: i64, run: &RunRecord) -> String {
  let error = match run.error.as_deref().filter(|error| !error.is_empty()) {
    Some(error) => format!("The run's error: {error}"),
    None => "The run gave no error text.".to_string(),
  };
  format!("iteration {iteration} failed without one tool call. {error}")
}
