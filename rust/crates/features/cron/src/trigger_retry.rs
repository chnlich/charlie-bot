//! The retry of a scheduled fire whose bound turn ended on a quota error before the fire's round started.
//!
//! A prompt fire queues its trigger input in the bound session, and the turn that claims the input decides the round. A
//! turn that ends on a quota error consumes the input, so the fire starts no round and nothing runs it again. That turn
//! reports the input here (`on_lost_turn`). The fire then runs once more: the same input is recorded as the task's
//! pending retry, at the reset the failure names or else at the next whole minute, and the scheduler admits it at that
//! time (`admit_due`). A pending retry counts as a queued input for the cron skip rules.
//!
//! Before a retry is recorded or admitted, the duplicate check runs. A `--bound-task` round of the task that started at
//! or after the fire means the turn already acted on the fire, so the retry is skipped and the skip reason is recorded.
//! A retry input that ends on a quota error too records the fire as failed, and it is never retried again.
//! Quota step 0 skips the retry of a covered session's scheduled fire too (`charliebot_services::quota_paced`).

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::lost_turn::LostTurn;
use charliebot_services::quota_paced::{is_run_now_firing, stop_refusal};
use charliebot_store::CompactValue;
use charliebot_store::control_events::ACTOR_SYSTEM;
use charliebot_store::metadata::{LAST_RUN_STATUS, TASK_SCHEDULE_SLOTS, UtcDateTime};
use charliebot_tasks::dispatch::Dispatcher;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::Duration;

use crate::config::ScheduledTaskConfig;
use crate::fire_log;
use crate::fire_timing::{FireDelay, TickTiming, parse_instant, with_sentence};
use crate::loader;
use crate::rounds::{ARCHIVED_BINDING_SKIP, round_task_of};
use crate::schedule::isoformat_text;
use crate::task_slots::update_task_slot;
use charliebot_store::cron_ids::{RETRY_SUFFIX, parse_firing_ref};

/// The key, in a task's entry of `TASK_SCHEDULE_SLOTS`, holding the retry that the task's session has pending, or null.
const PENDING_RETRY: &str = "pending_retry";

/// A fire's retry: the trigger input to admit again with its content, the time the fire was admitted, and the time the
/// retry resumes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PendingRetry {
  pub(crate) input_id: String,
  pub(crate) content: String,
  pub(crate) fired_at: UtcDateTime,
  pub(crate) resume_at: UtcDateTime,
}

/// The owner of the trigger inputs that a turn lost on a quota error: it records each fire's retry, or closes a retry
/// that failed as well.
pub(crate) fn on_lost_turn<'a>(
  features: &'a FeatureContext,
  lost: LostTurn,
) -> BoxFuture<'a, anyhow::Result<()>> {
  Box::pin(async move {
    for trigger in &lost.triggers {
      let Some(input_id) = trigger.get("id").and_then(CompactValue::as_str) else { continue };
      let Some((task, firing)) = parse_firing_ref(input_id) else { continue };
      if firing.ends_with(RETRY_SUFFIX) {
        record_failure(features, &lost.session_id, task, &lost.reason).await?;
      } else if let Some(round) =
        round_started_since(features, &lost.session_id, task, fired_at(trigger)?)?
      {
        let skipped_at = task_clock(features, task)?;
        let reason = duplicate_reason(&round);
        record_skip(features, &lost.session_id, task, firing, &skipped_at, false, &reason).await?;
      } else {
        schedule(features, &lost, task, input_id, trigger).await?;
      }
    }
    Ok(())
  })
}

/// Admit a task's pending retry once its resume time has come, on the bound session. The duplicate check runs first: a
/// round that started at or after the fire closes the retry as skipped instead. The tick's timing gives the clock, and
/// the lines are written in the task's timezone, as the scheduler's lines are.
pub(crate) async fn admit_due(
  features: &FeatureContext,
  dispatcher: &Dispatcher,
  task: &ScheduledTaskConfig,
  timing: &TickTiming,
) -> anyhow::Result<()> {
  let Some(session_id) = task.session_id.as_deref() else { return Ok(()) };
  let Some(pending) = pending_retry(features, &task.name, session_id)? else { return Ok(()) };
  let now = timing.woke_at();
  let resume_at = parse_instant(&pending.resume_at.to_isoformat_text())?;
  if resume_at > now {
    return Ok(());
  }
  let timezone = task.timezone.parse::<Tz>()?;
  let decided_at = isoformat_text(&now.with_timezone(&timezone))?;
  let due = retry_due(&pending.input_id)?;
  if let Some(round) = round_started_since(features, session_id, &task.name, pending.fired_at)? {
    let reason = duplicate_reason(&round);
    record_skip(features, session_id, &task.name, &due, &decided_at, true, &reason).await?;
  } else if features.store.task_state(session_id)? != "open" {
    record_skip(features, session_id, &task.name, &due, &decided_at, true, ARCHIVED_BINDING_SKIP)
      .await?;
  } else if let Some(reason) = stop_hold(features, task, session_id, &due, now)? {
    record_skip(features, session_id, &task.name, &due, &decided_at, true, &reason).await?;
  } else {
    let delay = FireDelay::decided(parse_instant(&due)?, Some(resume_at), timing);
    let content = with_sentence(pending.content.clone(), delay.late_sentence().as_deref());
    dispatcher
      .admit_input(
        session_id,
        event_types::SCHEDULED_TRIGGER,
        &content,
        ACTOR_SYSTEM,
        json!({(event_types::INPUT_ID): pending.input_id}),
      )
      .await?;
    let decision = dispatcher.dispatch_pending(session_id).await?;
    fire_log::dispatched(&task.name, &due, &decided_at, true, &decision, &delay)?;
  }
  update_task_slot(features, session_id, &task.name, json!({PENDING_RETRY: null})).await
}

/// Why the retry of the fire due at `due` does not start: quota step 0 holds it, unless a run-now started that fire.
fn stop_hold(
  features: &FeatureContext,
  task: &ScheduledTaskConfig,
  session_id: &str,
  due: &str,
  now: DateTime<Utc>,
) -> anyhow::Result<Option<String>> {
  if is_run_now_firing(due)? {
    return Ok(None);
  }
  if !task.is_prompt() {
    return Ok(None);
  }
  let now = UtcDateTime::parse(&now.to_rfc3339())?;
  stop_refusal(&features.store, &*features.config.get()?, session_id, now)
}

/// The retry that a task's session has pending, or `None`.
pub(crate) fn pending_retry(
  features: &FeatureContext,
  task_name: &str,
  session_id: &str,
) -> anyhow::Result<Option<PendingRetry>> {
  let session = features.store.get_session_cached_or_read_sync(session_id)?.ok_or_else(|| {
    anyhow::anyhow!("scheduled task '{task_name}' bound session {session_id} does not exist")
  })?;
  session
    .extra
    .get(TASK_SCHEDULE_SLOTS)
    .and_then(|slots| slots.get(task_name))
    .and_then(|entry| entry.get(PENDING_RETRY))
    .filter(|value| !value.is_null())
    .map(|value| serde_json::from_value::<PendingRetry>(value.clone()).map_err(anyhow::Error::from))
    .transpose()
}

/// Record a fire's retry as pending. Its resume time is the reset the failure names when that is still ahead, and else
/// the next whole minute.
async fn schedule(
  features: &FeatureContext,
  lost: &LostTurn,
  task_name: &str,
  input_id: &str,
  trigger: &CompactValue,
) -> anyhow::Result<()> {
  let now = UtcDateTime::now();
  let resume_at = match lost.resets_at {
    Some(reset) if reset > now => reset,
    _ => next_minute(now)?,
  };
  let content = trigger
    .get("content")
    .and_then(CompactValue::as_str)
    .ok_or_else(|| anyhow::anyhow!("scheduled trigger {input_id} has no content"))?;
  let pending = PendingRetry {
    input_id: format!("{input_id}{RETRY_SUFFIX}"),
    content: content.to_string(),
    fired_at: fired_at(trigger)?,
    resume_at,
  };
  tracing::info!(
    task = task_name,
    session = %lost.session_id,
    retry = %pending.input_id,
    resume_at = %resume_at.to_isoformat_text(),
    "scheduled_trigger_retry_pending"
  );
  update_task_slot(features, &lost.session_id, task_name, json!({PENDING_RETRY: pending})).await
}

/// The bound round of `task_name` that the session started at or after `since`, or `None`.
fn round_started_since(
  features: &FeatureContext,
  session_id: &str,
  task_name: &str,
  since: UtcDateTime,
) -> anyhow::Result<Option<String>> {
  for leaf_id in features.store.child_ids(session_id)? {
    let leaf = features
      .store
      .get_session_cached_or_read_sync(&leaf_id)?
      .ok_or_else(|| anyhow::anyhow!("worker {leaf_id} of session {session_id} does not exist"))?;
    if leaf.created_at >= since && round_task_of(features, &leaf_id)?.as_deref() == Some(task_name)
    {
      return Ok(Some(leaf_id));
    }
  }
  Ok(None)
}

/// The due time of a retry's fire: the firing that its input id names, without the retry suffix.
fn retry_due(input_id: &str) -> anyhow::Result<String> {
  let (_, firing) = parse_firing_ref(input_id)
    .ok_or_else(|| anyhow::anyhow!("the retry input {input_id} names no fire"))?;
  Ok(firing.strip_suffix(RETRY_SUFFIX).unwrap_or(firing).to_string())
}

/// Record a fire that is skipped, with the reason, as the scheduler records its other skips. `retry` marks a skip of a
/// retry's admission; a fire that a round superseded before its first turn is not a retry. `due` is the fire's due
/// time, and `skipped_at` is the clock in the task's timezone.
async fn record_skip(
  features: &FeatureContext,
  session_id: &str,
  task_name: &str,
  due: &str,
  skipped_at: &str,
  retry: bool,
  reason: &str,
) -> anyhow::Result<()> {
  fire_log::skipped(task_name, due, skipped_at, retry, reason);
  update_task_slot(features, session_id, task_name, json!({LAST_RUN_STATUS: "skipped"})).await?;
  features
    .store
    .persist_and_broadcast(
      session_id,
      json!({
        "type": event_types::SCHEDULED_RUN_SKIPPED,
        "task": task_name,
        "skipped_at": skipped_at,
        "reason": reason,
      }),
    )
    .await?;
  Ok(())
}

/// Record a fire whose retry ended on a quota error too: the fire is failed, with the failure's reason.
async fn record_failure(
  features: &FeatureContext,
  session_id: &str,
  task_name: &str,
  reason: &str,
) -> anyhow::Result<()> {
  update_task_slot(features, session_id, task_name, json!({LAST_RUN_STATUS: "failed"})).await?;
  features
    .store
    .persist_and_broadcast(
      session_id,
      json!({
        "type": event_types::ASSISTANT_ERROR,
        "content": format!("scheduled task '{task_name}' did not run: its retry failed as well: {reason}"),
      }),
    )
    .await?;
  Ok(())
}

/// The clock now, in the task's timezone, as the scheduler's lines write it. A lost turn has no tick, so the task's
/// timezone comes from the cron tree.
fn task_clock(features: &FeatureContext, task_name: &str) -> anyhow::Result<String> {
  let cfg = features.config.get()?;
  let snapshot = loader::read_snapshot(features, &cfg)?;
  let task = snapshot
    .tasks
    .iter()
    .find(|task| task.name == task_name)
    .ok_or_else(|| anyhow::anyhow!("scheduled task '{task_name}' is not in the cron tree"))?;
  let timezone = task.timezone.parse::<Tz>()?;
  isoformat_text(&Utc::now().with_timezone(&timezone))
}

fn duplicate_reason(round: &str) -> String {
  format!("retry skipped: bound round {round} already started after the fire")
}

fn fired_at(trigger: &CompactValue) -> anyhow::Result<UtcDateTime> {
  let text = trigger
    .get("timestamp")
    .and_then(CompactValue::as_str)
    .ok_or_else(|| anyhow::anyhow!("scheduled trigger has no timestamp"))?;
  Ok(UtcDateTime::parse(text)?)
}

/// The first whole minute after `now`.
fn next_minute(now: UtcDateTime) -> anyhow::Result<UtcDateTime> {
  let minute = now.into_inner().replace_second(0)?.replace_nanosecond(0)?;
  Ok(UtcDateTime::from(minute + Duration::minutes(1)))
}
