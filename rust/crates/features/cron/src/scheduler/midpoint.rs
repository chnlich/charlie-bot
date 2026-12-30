//! The extra wake half a period before each regular tick, which checks only the prompt tasks' midpoints (`pacing`).

use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use chrono::{DateTime, Utc};

use super::CronScheduler;
use crate::config::ScheduledTaskConfig;
use crate::error_chain::chain_text;
use crate::fire_timing::{TickTiming, midpoint_wake, sleep_until};

impl CronScheduler {
  /// Sleeps to the midpoint wake before `wake_target` and ticks there. A wake already past is not run.
  pub(super) async fn tick_midpoint(&self, wake_target: DateTime<Utc>, started_at: DateTime<Utc>) {
    let midpoint = midpoint_wake(wake_target);
    if midpoint < Utc::now() {
      return;
    }
    sleep_until(midpoint).await;
    if let Err(error) = self.tick_woken(TickTiming::woken(midpoint, started_at)).await {
      tracing::error!(error = %chain_text(&self.features, &error), "scheduler_tick_error");
    }
  }

  /// Starts the tick work of each enabled bound prompt task: a midpoint wake does nothing else.
  pub(super) fn start_midpoint_ticks(
    &self,
    tasks: Vec<ScheduledTaskConfig>,
    cfg: &Arc<CharlieBotConfig>,
    timing: TickTiming,
  ) {
    for task in tasks {
      if task.enabled && task.is_prompt() && task.session_id.is_some() {
        self.start_task_tick(task, cfg.clone(), timing);
      }
    }
  }
}
