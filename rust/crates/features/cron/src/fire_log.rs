//! The server-log line of each due scheduled fire's outcome.
//!
//! Each task's tick work writes one line when it decides a due fire: skipped, refused, deferred behind a run holding
//! the session's inputs, or delivered. A skip also reaches the bound session's chat log; the server log is the record
//! that names every due fire of every task. `decided_at` is the tick's clock, and the line's own timestamp is the time
//! the outcome was written, so the gap between `due`, `decided_at` and the line's timestamp shows where a late fire
//! waited. A fire whose task names an `improve_host` also writes the host check's line before its outcome line: the
//! time the check took, which tells a wait on the host check apart from a wait on the tick. The host check line is not
//! an outcome; each decided fire still writes exactly one outcome line.
//!
//! A delivered line also names the fire's delay: `delay_ms` runs from the due time to the moment the outcome is written,
//! and `cause` names the largest of its stretches (`hold_ms`, `boot_ms`, `cadence_ms`, `runtime_lag_ms`, `host_gate_ms`,
//! `tick_work_ms`). A deferred line names the delay and its cause the same way, in `delay_ms` and `cause`. A skipped,
//! deferred or delivered line carries `retry`: `true` marks a lost turn's retry, whose `due` is the due time of the fire
//! it retries.
//!
//! Two paths stop the tick before it decides a fire, and write no outcome line. A changed cron resets the task's
//! schedule and writes `scheduler_cron_changed` with the task name only. An error writes `scheduler_task_error`, and
//! the fire stays due for the next tick.

use std::time::{Duration, Instant};

use charliebot_core::log_events;
use charliebot_services::FeatureContext;
use serde_json::Value;

use crate::config::ScheduledTaskConfig;
use crate::fire_timing::{FireDelay, TickTiming};
use crate::host_gate;

/// The reason a due fire waits when the server stops before the tick starts its handler.
const STOPPING_REASON: &str = "the server is stopping; the fire stays due for its next start";

/// The host check of a due fire, timed. The line is written only for a task that names an `improve_host`.
pub(crate) async fn host_check_hold(
  features: &FeatureContext,
  task: &ScheduledTaskConfig,
  due: &str,
  timing: &mut TickTiming,
) -> anyhow::Result<Option<String>> {
  let started = Instant::now();
  let hold = host_gate::hold_reason(features, task).await?;
  let elapsed = started.elapsed();
  timing.add_host_gate(elapsed);
  if let Some(host) = task.improve_host.as_deref() {
    host_gated(&task.name, due, host, elapsed, hold.is_some());
  }
  Ok(hold)
}

/// The reason a due fire is skipped while its task's previous handler still runs.
pub(crate) const HANDLER_BUSY_REASON: &str = "previous handler still running";

/// A due fire that the tick deferred because the server is stopping before it starts the fire's handler.
pub(crate) fn stopping(task: &str, due: &str, decided_at: &str, delay: &FireDelay) {
  deferred(task, due, decided_at, false, STOPPING_REASON, delay);
}

/// A refusal of a run. It is a due fire's outcome when `scheduled` marks the run as one; an operator's own run
/// writes no line.
pub(crate) fn refused_if(scheduled: bool, task: &str, due: &str, decided_at: &str, reason: &str) {
  if scheduled {
    refused(task, due, decided_at, reason);
  }
}

/// A due fire that a rule skipped, with the reason the bound session's chat log records. `retry` marks a line written for
/// a lost turn's retry of the fire due at `due`.
pub(crate) fn skipped(task: &str, due: &str, decided_at: &str, retry: bool, reason: &str) {
  tracing::info!(task, due, decided_at, retry, reason, "scheduled_fire_skipped");
}

/// The host check of a due fire whose task names `host`: how long the check took, and whether it held the fire.
pub(crate) fn host_gated(task: &str, due: &str, host: &str, elapsed: Duration, held: bool) {
  tracing::info!(
    task,
    due,
    host,
    elapsed_ms = elapsed.as_millis(),
    held,
    "scheduled_fire_host_gated"
  );
}

/// A due fire that the bound session refused: its backend cannot take it, or its occurrence failed.
pub(crate) fn refused(task: &str, due: &str, decided_at: &str, reason: &str) {
  tracing::warn!(task, due, decided_at, reason, "scheduled_fire_refused");
}

/// A due fire whose input the bound session took while a run of the session holds its inputs. The input stays queued
/// and launches when that run ends. `delay` names how late the fire was decided, and the cause of that delay.
pub(crate) fn deferred(
  task: &str,
  due: &str,
  decided_at: &str,
  retry: bool,
  reason: &str,
  delay: &FireDelay,
) {
  tracing::info!(
    task,
    due,
    decided_at,
    retry,
    reason,
    delay_ms = delay.delay_ms,
    cause = delay.cause,
    "scheduled_fire_deferred"
  );
}

/// A due fire that launched: an input the bound session took, or a handler or steps round that started. `delay` names
/// how late the fire was decided and the cause of the share that was late.
pub(crate) fn delivered(task: &str, due: &str, decided_at: &str, retry: bool, delay: &FireDelay) {
  tracing::info!(
    task,
    due,
    decided_at,
    retry,
    delay_ms = delay.delay_ms,
    cause = delay.cause,
    hold_ms = delay.hold_ms,
    boot_ms = delay.boot_ms,
    cadence_ms = delay.cadence_ms,
    runtime_lag_ms = delay.runtime_lag_ms,
    host_gate_ms = delay.host_gate_ms,
    tick_work_ms = delay.tick_work_ms,
    "{}",
    log_events::SCHEDULED_FIRE_DELIVERED
  );
}

/// The line of a due fire whose input a dispatch of the session decided: launched, or held behind the run that
/// holds the session's inputs, with the reason the dispatch gives. A decision without a `launch` or a `reason` is
/// an error.
pub(crate) fn dispatched(
  task: &str,
  due: &str,
  decided_at: &str,
  retry: bool,
  decision: &Value,
  delay: &FireDelay,
) -> anyhow::Result<()> {
  let launch = decision
    .get("launch")
    .and_then(Value::as_bool)
    .ok_or_else(|| anyhow::anyhow!("the dispatch decision of task {task} names no launch"))?;
  if launch {
    delivered(task, due, decided_at, retry, delay);
    return Ok(());
  }
  let reason = decision.get("reason").and_then(Value::as_str).ok_or_else(|| {
    anyhow::anyhow!("the dispatch decision of task {task} holds the input and names no reason")
  })?;
  deferred(task, due, decided_at, retry, reason, delay);
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use charliebot_core::test_support::LogCapture;
  use serde_json::json;

  use super::{dispatched, host_gated};
  use crate::fire_timing::{FireDelay, TickTiming};
  use chrono::{TimeZone, Utc};

  fn on_time_delay() -> FireDelay {
    let at = Utc.with_ymd_and_hms(2026, 12, 17, 22, 7, 0).unwrap();
    FireDelay::decided(at, None, &TickTiming::at(at))
  }

  #[test]
  fn a_host_check_that_held_a_fire_writes_its_task_due_host_and_elapsed_time() {
    let log = LogCapture::default();
    let _guard = log.install();

    host_gated(
      "synthetic-fire-task",
      "2026-12-17T14:07:00-08:00",
      "synthetic-host",
      Duration::from_millis(300_123),
      true,
    );

    let text = log.text();
    let line =
      text.lines().find(|line| line.contains("scheduled_fire_host_gated")).unwrap_or_default();
    assert!(line.contains("task=\"synthetic-fire-task\""), "{text}");
    assert!(line.contains("due=\"2026-12-17T14:07:00-08:00\""), "{text}");
    assert!(line.contains("host=\"synthetic-host\""), "{text}");
    assert!(line.contains("elapsed_ms=300123"), "{text}");
    assert!(line.contains("held=true"), "{text}");
  }

  #[test]
  fn a_dispatch_that_holds_the_input_writes_a_deferred_line_with_task_due_and_reason() {
    let log = LogCapture::default();
    let _guard = log.install();

    dispatched(
      "synthetic-fire-task",
      "2026-12-17T14:07:00-08:00",
      "2026-12-17T14:09:00-08:00",
      false,
      &json!({"launch": false, "reason": "run r1 already consumes this node's inputs"}),
      &on_time_delay(),
    )
    .unwrap();

    let text = log.text();
    let line =
      text.lines().find(|line| line.contains("scheduled_fire_deferred")).unwrap_or_default();
    assert!(line.contains("task=\"synthetic-fire-task\""), "{text}");
    assert!(line.contains("due=\"2026-12-17T14:07:00-08:00\""), "{text}");
    assert!(line.contains("reason=\"run r1 already consumes this node's inputs\""), "{text}");
  }

  #[test]
  fn a_dispatch_decision_that_names_no_launch_is_an_error() {
    let error = dispatched(
      "synthetic-fire-task",
      "due",
      "decided",
      false,
      &json!({"pending": 1}),
      &on_time_delay(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("names no launch"), "{error:#}");
  }
}
