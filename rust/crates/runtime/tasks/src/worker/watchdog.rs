use std::sync::Arc;
use std::time::SystemTime;

use anyhow::Context;
use charliebot_agents::transport::identity::ProcessIdentity;
use charliebot_agents::transport::kill::GroupOwner;
use charliebot_agents::transport::silence::{self, SilenceWatch, SilentTurnError};

use crate::run_support::resumed_turn_watch;

use super::Worker;

impl Worker {
  /// Recovers captured output without letting a silence judgment stand in for process exit.
  pub(super) async fn recover_final_stdout(
    &self,
    silence: &Option<Arc<SilenceWatch>>,
    is_alive: &(dyn Fn() -> bool + Send + Sync),
  ) -> anyhow::Result<()> {
    loop {
      let recover_silence = silence.clone();
      charliebot_agents::transport::final_stdout::recover(
        Arc::clone(&self.features.hooks),
        self.backend_option.as_ref(),
        &self.cfg,
        &self.data_dir,
        is_alive,
        move || {
          recover_silence
            .as_ref()
            .is_some_and(|watch| !watch.keeps_running(true) && watch.confirm_end().is_some())
        },
        charliebot_agents::transport::follow::TAIL_POLL_INTERVAL,
      )
      .await?;

      if !is_alive() {
        return Ok(());
      }
      let Some(watch) = silence.as_ref() else { return Ok(()) };
      if watch.confirm_end().is_some() {
        self.end_silent_resume(silence, is_alive, false).await?;
        if !is_alive() || watch.end().message().is_none() {
          continue;
        }
      }
      return Ok(());
    }
  }

  /// The silence rule of this resumed run, measured from the run's recorded start.
  pub(super) fn resumed_watch(&self) -> anyhow::Result<Option<Arc<SilenceWatch>>> {
    let Some(option) = self.backend_option.as_ref() else { return Ok(None) };
    let started_at = self
      .thread
      .lock()
      .expect("thread metadata mutex is not poisoned")
      .started_at
      .context("a resumed run has no recorded start")?;
    resumed_turn_watch(
      &self.features.hooks,
      option,
      &self.cfg,
      &self.data_dir,
      &self.working_dir,
      self.held_native_id.as_deref(),
      SystemTime::from(started_at.into_inner()),
    )
  }

  /// Ends a resumed run that the silence rule ended, unless completion or cancellation has already won.
  pub(super) async fn end_silent_resume(
    &self,
    silence: &Option<Arc<SilenceWatch>>,
    is_alive: &(dyn Fn() -> bool + Send + Sync),
    progress_confirmed: bool,
  ) -> anyhow::Result<()> {
    let Some(message) = silence.as_ref().and_then(|watch| {
      if progress_confirmed { watch.end().message() } else { watch.confirm_end() }
    }) else {
      return Ok(());
    };
    if self.features.store.run_has_terminal_outcome(&self.session_id, &self.thread_id)? {
      anyhow::bail!("the resumed run already has a terminal outcome");
    }
    let facts = self.features.store.load_all_facts(&self.session_id)?;
    let cancelled =
      charliebot_store::run_records::stop_requested_in_events(&facts, &self.thread_id, None);
    if cancelled {
      return Ok(());
    }
    let identity = {
      let thread = self.thread.lock().expect("thread metadata mutex is not poisoned");
      ProcessIdentity {
        pid: thread.pid.context("a silent resumed run has no recorded pid")?,
        pid_start: thread.pid_start.clone(),
      }
    };
    let serve = self
      .backend_option
      .as_ref()
      .and_then(|option| self.features.hooks.serve_transport(&option.backend_type));
    if silence::terminate_confirmed_silent_turn(
      &message,
      &identity,
      GroupOwner::Record(&self.cfg.charliebot_home),
      is_alive,
      serve.as_deref(),
    )
    .await?
    {
      anyhow::bail!(SilentTurnError(message));
    }
    Ok(())
  }
}
