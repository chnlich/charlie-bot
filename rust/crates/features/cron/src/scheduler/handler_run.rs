//! A run-now of a handler task. It runs as a handler run of the task's name, so a scheduled fire and another run-now of the
//! task see it in flight. The scheduler's `run_now` reaches it through `CronScheduler`.

use charliebot_core::config::CharlieBotConfig;
use charliebot_store::metadata::UtcDateTime;
use chrono::Utc;

use super::{CronScheduler, RUN_NOW_CUT, RUN_NOW_NOT_STARTED, RunError, TaskRunResult};
use crate::config::ScheduledTaskConfig;
use crate::fire_runs::{FireRunKind, Refused, WaitedRun};
use crate::fire_timing::TickTiming;

impl CronScheduler {
  /// Runs a handler task now as a handler run of its name, so a scheduled fire and another run-now of the task see it in
  /// flight. The run serves the time of the request. A handler run already in flight refuses this one, and nothing starts
  /// or is recorded.
  pub(super) async fn run_handler_now(
    &self,
    name: &str,
    task: ScheduledTaskConfig,
    cfg: CharlieBotConfig,
  ) -> Result<TaskRunResult, RunError> {
    let firing = UtcDateTime::now().to_isoformat_text();
    let fire_firing = firing.clone();
    let scheduler = self.clone();
    let fire = async move {
      scheduler.execute_task(task, Some(fire_firing), false, cfg, TickTiming::at(Utc::now())).await
    };
    match self
      .fire_runs
      .run_marked(&self.features.services.startup_stop, FireRunKind::Handler, name, firing, fire)
      .await
    {
      Ok(WaitedRun::Answered(result)) => {
        result.map_err(|error| RunError::Failed(format!("{error:#}")))
      }
      Ok(WaitedRun::Cut) => Err(RunError::Stopping(RUN_NOW_CUT.to_string())),
      Err(Refused::InFlight { firing }) => {
        Err(RunError::HandlerInFlight { task: name.to_string(), firing })
      }
      Err(Refused::Stopping) => Err(RunError::Stopping(RUN_NOW_NOT_STARTED.to_string())),
    }
  }
}
