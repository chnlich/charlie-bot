//! How the optional mark paces a prompt task's scheduled fires: no fire while the quota is tight, and one extra fire at
//! the midpoint of two neighbouring cron times while it is ample. `charliebot_services::optional_pacing` owns the mark
//! and the quota state.

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_services::optional_pacing::{QuotaState, covered, quota_pace, tight_refusal};
use charliebot_store::metadata::UtcDateTime;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use crate::config::ScheduledTaskConfig;
use crate::fire_timing::TickTiming;
use crate::schedule::CronExpression;

/// Why a scheduled fire of `task` does not start at `now`, or `None`. Only a prompt task is paced.
pub(crate) fn tight_hold(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  task: &ScheduledTaskConfig,
  session_id: &str,
  now: DateTime<Utc>,
) -> anyhow::Result<Option<String>> {
  if !task.is_prompt() {
    return Ok(None);
  }
  tight_refusal(&features.store, cfg, session_id, clock(now)?)
}

/// The extra fire that this tick reaches: the midpoint of the cron times around the tick's clock, when the task is
/// covered and the quota ample. The first tick at or after a midpoint reaches it, and the fire's due time stays the
/// midpoint. A midpoint before the scheduler's start or in a skipped tick's period is not caught up, and a task that
/// runs every minute has none: its next cron time is due at the tick that would reach it.
pub(crate) fn extra_fire(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  task: &ScheduledTaskConfig,
  session_id: &str,
  timezone: Tz,
  timing: &TickTiming,
) -> anyhow::Result<Option<DateTime<Tz>>> {
  if !task.is_prompt()
    || !covered(&features.store, session_id)?
    || quota_pace(cfg, clock(timing.woke_at())?).state != QuotaState::Ample
  {
    return Ok(None);
  }
  let now = timing.woke_at().with_timezone(&timezone);
  let expression = CronExpression::parse(&task.cron)?;
  let Some(previous) = expression.last_at_or_before(now)? else { return Ok(None) };
  let next = expression.next_after(now)?;
  let midpoint = previous + (next - previous) / 2;
  Ok(timing.reaches(midpoint.with_timezone(&Utc)).then_some(midpoint))
}

fn clock(now: DateTime<Utc>) -> anyhow::Result<UtcDateTime> {
  Ok(UtcDateTime::parse(&now.to_rfc3339())?)
}
