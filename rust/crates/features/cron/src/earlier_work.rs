//! The task's own earlier work that holds its next fire: a running handler, or a prompt task's trigger input, pending
//! retry or round in flight. The scheduler skips a cron time on it, and passes an extra time with no record.

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::config::ScheduledTaskConfig;
use crate::fire_runs::{FireRunKind, FireRuns};
use crate::{rounds, trigger_retry};

/// The reason the earlier work of `task` holds its next fire, or `None` when none does.
pub(crate) fn hold_reason(
  features: &FeatureContext,
  tasks: &TaskRuntime,
  fire_runs: &FireRuns,
  task: &ScheduledTaskConfig,
  cfg: &CharlieBotConfig,
  session_id: &str,
) -> anyhow::Result<Option<String>> {
  if task.handler.is_some() && fire_runs.is_running(FireRunKind::Handler, &task.name) {
    return Ok(Some("previous handler still running".to_string()));
  }
  if task.is_prompt()
    && let Some(input) =
      rounds::trigger_input_in_flight(features, &tasks.dispatch, task, session_id)?
  {
    return Ok(Some(format!("previous round still running ({input})")));
  }
  if let Some(retry) = trigger_retry::pending_retry(features, &task.name, session_id)? {
    return Ok(Some(format!("previous round still running (retry {})", retry.input_id)));
  }
  if let Some(round) = rounds::round_in_flight(features, task, session_id, cfg)? {
    return Ok(Some(format!("previous round still running ({round})")));
  }
  Ok(None)
}
