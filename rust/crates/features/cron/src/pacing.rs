//! How the quota_paced mark paces a prompt task's scheduled fires: below step 1 one of two or four cron times fires, and
//! above it the interval between two cron times also fires at its half or quarter points.
//! `charliebot_services::quota_paced` owns the mark and the quota step.

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_services::quota_paced::{QuotaStep, covered, quota_pace};
use charliebot_store::metadata::UtcDateTime;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use crate::config::ScheduledTaskConfig;
use crate::fire_timing::TickTiming;
use crate::schedule::CronExpression;

/// Why the step leaves out the cron time `due` of `task`, or `None`. Only a prompt task is paced.
pub(crate) fn left_out(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  task: &ScheduledTaskConfig,
  session_id: &str,
  due: DateTime<Tz>,
  now: DateTime<Utc>,
) -> anyhow::Result<Option<String>> {
  if !task.is_prompt() || !covered(&features.store, session_id)? {
    return Ok(None);
  }
  let pace = quota_pace(cfg, clock(now)?);
  let ordinal = match pace.step {
    QuotaStep::Half | QuotaStep::Quarter => CronExpression::parse(&task.cron)?.ordinal(due),
    _ => 0,
  };
  Ok((!pace.step.fires(ordinal)).then(|| pace.waits_reason()))
}

/// The extra fire that this tick reaches: a half or quarter point of the interval between the cron times around the
/// tick's clock, when the task is covered and the step is above 1. The first tick at or after a point reaches it, and
/// the fire's due time stays the point; a tick that reaches several fires the latest. A point before the scheduler's
/// start or in a skipped tick's period is not caught up, and a task that runs every minute has none: its next cron time
/// is due at the tick that would reach it.
pub(crate) fn extra_fire(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  task: &ScheduledTaskConfig,
  session_id: &str,
  timezone: Tz,
  timing: &TickTiming,
) -> anyhow::Result<Option<DateTime<Tz>>> {
  if !task.is_prompt() || !covered(&features.store, session_id)? {
    return Ok(None);
  }
  let parts = quota_pace(cfg, clock(timing.woke_at())?).step.parts();
  if parts == 1 {
    return Ok(None);
  }
  let now = timing.woke_at().with_timezone(&timezone);
  let expression = CronExpression::parse(&task.cron)?;
  let Some(previous) = expression.last_at_or_before(now)? else { return Ok(None) };
  let next = expression.next_after(now)?;
  let mut points = (1..parts).rev().map(|part| previous + (next - previous) * part / parts);
  Ok(points.find(|point| timing.reaches(point.with_timezone(&Utc))))
}

fn clock(now: DateTime<Utc>) -> anyhow::Result<UtcDateTime> {
  Ok(UtcDateTime::parse(&now.to_rfc3339())?)
}
