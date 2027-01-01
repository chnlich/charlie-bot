//! The worker run's refusal-retry glue: arming each process loop, planning the launch a refused attempt owes,
//! holding the attempt's errored result, and rebuilding the dead process's episode on a re-attach.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use charliebot_services::backend::{BackendLifecycle, CLAUDE_SESSION_ID_FIELD, Env, Launch};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Worker, WorkerProcess};
use crate::backend_retry;
use crate::refusal_retry::{self, PendingLaunch, RecoveredRefusal, RefusalRetry};

impl Worker {
  /// The lifecycle of the run's backend option, when the run has one.
  fn lifecycle(&self) -> anyhow::Result<Option<Arc<dyn BackendLifecycle>>> {
    let Some(option) = &self.backend_option else { return Ok(None) };
    Ok(Some(self.features.hooks.lifecycle_for(&option.backend_type)?))
  }

  /// The dead process's refusal episode a re-attach rebuilds from its rotated raw logs, when the run takes the
  /// refusal retry.
  pub(super) async fn recovered_refusal(&self) -> anyhow::Result<Option<RecoveredRefusal>> {
    if !self.refusal.lock().await.supported() {
      return Ok(None);
    }
    self
      .backend_option
      .as_ref()
      .map(|option| refusal_retry::recover(&self.data_dir, &option.model))
      .transpose()
  }

  /// Seeds the run's refusal watch with the dead process's recovered episode.
  pub(super) async fn seed_recovered(&self, recovered: &RecoveredRefusal) {
    let mut retry = self.refusal.lock().await;
    *retry = RefusalRetry::resume(retry.supported(), recovered);
  }

  /// Whether a followed dead process's refusal decision is still owed; `produced_output` is the follow's own
  /// output flag, which joins the dead scan's in the attempt's flag before the spawn runner's plan reads it.
  pub(super) async fn refusal_owed(&self, produced_output: bool) -> bool {
    let mut retry = self.refusal.lock().await;
    if !retry.attempt_refused() {
      return false;
    }
    retry.note_attempt_output(produced_output);
    true
  }
}

impl WorkerProcess<'_> {
  /// The environment, lifecycle and base prompt a refusal-aware process loop starts from: the launch clone gets
  /// the backend's env pair, a decided fallback's `--model` flag, and the prompt the retries rewrite.
  pub(super) async fn arm_refusal_retry(
    &mut self,
    launch: &mut Launch,
  ) -> anyhow::Result<(Env, Option<Arc<dyn BackendLifecycle>>, String)> {
    let mut env = self.worker.process_env()?;
    let lifecycle = self.worker.lifecycle()?;
    refusal_retry::insert_process_env(
      lifecycle.as_deref(),
      self.worker.backend_option.as_ref(),
      &mut env,
    );
    self.worker.refusal.lock().await.apply_fallback_flag(launch);
    let base_prompt = launch
      .prompt
      .clone()
      .or_else(|| {
        self.worker.turn_prompt.lock().expect("turn prompt mutex is not poisoned").clone()
      })
      .unwrap_or_else(|| self.worker.task_description.clone());
    Ok((env, lifecycle, base_prompt))
  }

  /// Decides the launch a refused attempt owes: retry on the configured model, fork and rewrite, fall back by
  /// category, or end the run. Runs at the loop's top, before the next process builds.
  pub(super) async fn plan_refusal_launch(
    &mut self,
    launch: &mut Launch,
    lifecycle: Option<&dyn BackendLifecycle>,
    base_prompt: &str,
  ) -> anyhow::Result<()> {
    let mut retry = self.worker.refusal.lock().await;
    if !retry.attempt_refused() {
      return Ok(());
    }
    let Some(option) = self.worker.backend_option.as_ref() else {
      return Err(anyhow::anyhow!("a refusal retry without a backend option"));
    };
    let Some(lifecycle) = lifecycle else {
      return Err(anyhow::anyhow!("a refusal retry without a backend lifecycle"));
    };
    let session_id = launch
      .resume_id
      .clone()
      .or_else(|| {
        launch
          .backend_kwargs
          .get(CLAUDE_SESSION_ID_FIELD)
          .and_then(Value::as_str)
          .map(str::to_string)
      })
      .or_else(|| self.worker.thread_native_id(lifecycle))
      .or_else(|| self.worker.held_native_id.clone());
    let pending = retry
      .plan_next(
        lifecycle,
        &self.worker.cfg,
        option,
        &launch.backend_kwargs,
        session_id.as_deref(),
        base_prompt,
      )
      .await?;
    match &pending {
      PendingLaunch::Terminal { message } => {
        return Err(anyhow::anyhow!(message.clone()));
      }
      PendingLaunch::Launch { resume_id, fresh, notice, model, .. } => {
        let progress_model = model.as_deref().unwrap_or(option.model.as_str());
        let event = retry.progress_event(notice, Some(progress_model));
        self.sink.persist_and_broadcast(event).await?;
        RefusalRetry::apply_pending(launch, &pending);
        retry.apply_fallback_flag(launch);
        retry.begin_attempt();
        if *fresh {
          // The fork found no clean predecessor: the fresh conversation takes a new preassigned id, so
          // the refused session's id never names it. The first retry already moved the preassigned id
          // into `resume_id`, so the kwarg may be gone; the rotation needs one to replace.
          launch
            .backend_kwargs
            .entry(CLAUDE_SESSION_ID_FIELD.to_string())
            .or_insert_with(|| json!(Uuid::new_v4().to_string()));
          backend_retry::rotate_preassigned_session_id(
            &mut launch.backend_kwargs,
            &self.worker.features,
            Some(option.backend_type.as_str()),
            &self.worker.thread,
          )?;
        } else if let Some(resume_id) = resume_id {
          let mut thread =
            self.worker.thread.lock().expect("thread metadata mutex is not poisoned");
          lifecycle.assign_thread_native_id(&mut thread, Some(resume_id.as_str()));
        }
      }
    }
    Ok(())
  }

  /// Whether the attempt that just ended refused; notes its output flag for the decision the loop's top plans.
  pub(super) async fn refusal_ended(&self) -> bool {
    let worker = self.worker;
    let produced_output = self.sink.produced_output.load(Ordering::Acquire);
    let mut retry = worker.refusal.lock().await;
    if !retry.attempt_refused() {
      return false;
    }
    retry.note_attempt_output(produced_output);
    true
  }
}
