//! The refusal-retry glue of a turn's process loop: arming each launch with the backend's env pair, planning the
//! launch a refused attempt owes at the loop's top, and holding the attempt's errored refusal result.

use charliebot_agents::runner::AgentRunner;
use charliebot_services::backend::{Launch, LaunchWatch};
use serde_json::Value;

use super::TurnProcess;
use crate::backend_retry::TurnAttemptRetry;
use crate::refusal_retry::{self, PendingLaunch, RefusalRetry};

impl TurnProcess<'_> {
  /// Clones the launch, arms the refusal env pair on this turn's environment, and returns the owned launch with
  /// the prompt the retries rewrite. The attempt's session slot starts empty for the first process.
  pub(super) fn arm_refusal_retry(&mut self, launch: &Launch) -> anyhow::Result<(Launch, String)> {
    let launch = launch.clone();
    let lifecycle = self.features.hooks.lifecycle_for(&self.option.backend_type)?;
    refusal_retry::insert_process_env(Some(lifecycle.as_ref()), Some(&self.option), &mut self.env);
    let base_prompt = launch
      .prompt
      .clone()
      .or_else(|| self.continuation.clone())
      .unwrap_or_else(|| self.item.user_content.clone());
    self.attempt_session_id = None;
    Ok((launch, base_prompt))
  }

  /// Decides the launch a refused attempt owes: retry on the configured model, fork and rewrite, fall back by
  /// category, or end the turn. Runs at the loop's top, before the next process builds.
  pub(super) async fn plan_refusal_launch(
    &mut self,
    launch: &mut Launch,
    base_prompt: &str,
  ) -> anyhow::Result<()> {
    if !self.refusal.attempt_refused() {
      return Ok(());
    }
    let session_id = self.attempt_session_id.clone().or_else(|| {
      self.cc_session_id.lock().expect("native session id mutex is not poisoned").clone()
    });
    let lifecycle = self.features.hooks.lifecycle_for(&self.option.backend_type)?;
    let pending = self
      .refusal
      .plan_next(
        lifecycle.as_ref(),
        &self.item.cfg,
        &self.option,
        &launch.backend_kwargs,
        session_id.as_deref(),
        base_prompt,
      )
      .await?;
    match &pending {
      PendingLaunch::Terminal { message } => {
        self.error_event_messages.push(message.clone());
        return Err(anyhow::anyhow!(message.clone()));
      }
      PendingLaunch::Launch { resume_id, fresh, notice, model, .. } => {
        let progress_model = model.as_deref().unwrap_or(self.option.model.as_str());
        let metadata = self.item.session_metadata();
        (self.item.callbacks.persist_and_broadcast)(
          metadata.id.clone(),
          self.refusal.progress_event(notice, Some(progress_model)),
        )
        .await?;
        RefusalRetry::apply_pending(launch, &pending);
        self.refusal.apply_fallback_flag(launch);
        // The conversation id follows the attempt that will answer: the fork's id, the pre-fork id the
        // frontier fallback returns to, or nothing while a fresh session's id is still unknown.
        let next_native = if *fresh {
          None
        } else {
          resume_id.clone().or_else(|| {
            self.cc_session_id.lock().expect("native session id mutex is not poisoned").clone()
          })
        };
        *self.cc_session_id.lock().expect("native session id mutex is not poisoned") = next_native;
        self.refusal.begin_attempt();
        self.attempt_session_id = None;
        self.tracker.lock().expect("run timing mutex is not poisoned").reset_attempt();
      }
    }
    Ok(())
  }

  /// Notes the ended attempt's output when it refused, telling the caller to plan the next launch instead.
  pub(super) fn note_refused_attempt(&mut self, produced_output: bool) -> bool {
    if !self.refusal.attempt_refused() {
      return false;
    }
    self.refusal.note_attempt_output(produced_output);
    true
  }

  /// Holds the attempt's errored refusal result with its other held errors: the refusal decision at the attempt's
  /// end retries, falls back, or ends the turn on the refusal's own report, and it must not read as a quota or
  /// temporary failure first.
  pub(super) async fn hold_refusal_error(
    &mut self,
    attempt: &mut TurnAttemptRetry,
    runner: &AgentRunner,
    event: &Value,
    watch: Option<&mut (dyn LaunchWatch + '_)>,
  ) -> anyhow::Result<()> {
    attempt.held_api_error_events.push(event.clone());
    TurnAttemptRetry::observe_watch(runner, watch, event).await
  }
}
