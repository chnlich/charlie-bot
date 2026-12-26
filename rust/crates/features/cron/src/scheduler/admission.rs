//! Admission of a due fire into its bound session: a prompt fire's trigger input, and an occurrence whose work the
//! store already holds. The scheduler's tick reaches both through `CronScheduler`.

use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_store::control_events::ACTOR_SYSTEM;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};
use chrono_tz::Tz;
use serde_json::json;

use super::{CronScheduler, TaskRunResult};
use crate::config::ScheduledTaskConfig;
use crate::fire_log;
use crate::fire_timing::{FireDelay, TickTiming, parse_instant, with_sentence};
use crate::occurrence::{AdmittedOccurrence, UNLAUNCHED_STEP_ZERO_ERROR};
use crate::schedule::isoformat_text;
use crate::session_input;
use charliebot_store::cron_ids::firing_ref;

impl CronScheduler {
  /// A prompt task's fire: its trigger input goes to the bound session, which decides whether and when the round runs.
  /// A template that cannot be read posts an error to the session and records a skip, and no worker starts.
  pub(super) async fn admit_prompt_fire(
    &self,
    session: &SessionMetadata,
    task: &ScheduledTaskConfig,
    firing: &str,
    scheduled: bool,
    timing: TickTiming,
  ) -> anyhow::Result<TaskRunResult> {
    let now = timing.woke_at();
    let repo_root = Arc::clone(&self.features.services.repo_root);
    match session_input::trigger_text(&repo_root, task) {
      Ok(text) => {
        // A scheduled fire's delay is named in the trigger input when it reaches the session late.
        let delay = if scheduled {
          Some(FireDelay::decided(parse_instant(firing)?, None, &timing))
        } else {
          None
        };
        let text =
          with_sentence(text, delay.as_ref().and_then(FireDelay::late_sentence).as_deref());
        let dispatcher = &self.tasks.dispatch;
        dispatcher
          .admit_input(
            &session.id,
            event_types::SCHEDULED_TRIGGER,
            &text,
            ACTOR_SYSTEM,
            json!({(event_types::INPUT_ID): firing_ref(&task.name, firing)}),
          )
          .await?;
        let decision = dispatcher.dispatch_pending(&session.id).await?;
        if let Some(delay) = &delay {
          let decided_at = isoformat_text(&now.with_timezone(&task.timezone.parse::<Tz>()?))?;
          fire_log::dispatched(&task.name, firing, &decided_at, false, &decision, delay)?;
        }
        self.record_bound_fire(session, task, now, "delivered").await?;
      }
      Err(unreadable) => {
        self
          .post_fire_error(
            session,
            &format!("scheduled task '{}' did not run: {}", task.name, unreadable.message()),
            false,
          )
          .await?;
        let timezone = task.timezone.parse::<Tz>()?;
        let skipped_at = isoformat_text(&now.with_timezone(&timezone))?;
        self.record_skip(&session.id, &task.name, firing, skipped_at, unreadable.reason()).await?;
      }
    }
    Ok(TaskRunResult { session_id: session.id.clone(), thread_id: None })
  }

  /// Resolves a due occurrence whose work the store already holds (see `occurrence`). The occurrence is recorded as
  /// delivered or failed, and is not skipped. A queued prompt input is dispatched, not admitted again. A step 0 that
  /// never launched ends failed with the restart named, so its occurrence starts no second run and the next due fire
  /// is not held by it.
  pub(super) async fn resolve_admitted_occurrence(
    &self,
    session: &SessionMetadata,
    task: &ScheduledTaskConfig,
    due: &str,
    admitted: AdmittedOccurrence,
    timing: TickTiming,
  ) -> anyhow::Result<()> {
    let now = timing.woke_at();
    let decided_at = isoformat_text(&now.with_timezone(&task.timezone.parse::<Tz>()?))?;
    let delay = FireDelay::decided(parse_instant(due)?, None, &timing);
    match admitted {
      AdmittedOccurrence::PromptInput => {
        let decision = self.tasks.dispatch.dispatch_pending(&session.id).await?;
        fire_log::dispatched(&task.name, due, &decided_at, false, &decision, &delay)?;
        self.record_bound_fire(session, task, now, "delivered").await?;
      }
      AdmittedOccurrence::StepZeroStarted => {
        fire_log::delivered(&task.name, due, &decided_at, false, &delay);
        self.record_bound_fire(session, task, now, "delivered").await?;
      }
      AdmittedOccurrence::StepZeroUnlaunched { leaf_id, run_id } => {
        fire_log::refused(&task.name, due, &decided_at, UNLAUNCHED_STEP_ZERO_ERROR);
        tracing::warn!(task = %task.name, run = %run_id, "scheduled_step_zero_unlaunched_after_restart");
        let outcome = RunOutcome {
          error: Some(UNLAUNCHED_STEP_ZERO_ERROR.to_string()),
          ..RunOutcome::new(RunOutcomeKind::Failed)
        };
        self.tasks.dispatch.finish_run(&leaf_id, &run_id, outcome).await?;
        self
          .tasks
          .completion
          .archive_unsuccessful_worker(&leaf_id, &run_id, RunOutcomeKind::Failed.as_str())
          .await?;
        self.record_bound_fire(session, task, now, "failed").await?;
      }
    }
    Ok(())
  }
}
