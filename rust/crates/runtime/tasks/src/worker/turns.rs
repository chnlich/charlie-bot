//! The turns of a task run. A turn is the run's launches on one conversation, and each turn ends at the turn-end
//! checkpoint of its session. A checkpoint that continues makes its prompt the next launch's prompt, and that launch
//! resumes the conversation the turn produced. The terminal events come after the turn a checkpoint finishes.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Context;
use charliebot_agents::launch_loop::{RunProcess, run_launches};
use charliebot_core::config::BackendOption;

use super::{RunSink, Worker};
use crate::native_session;
use crate::refusal_retry::{RecoveredRefusal, RefusalRetry};
use crate::turn_hooks::{self, Checkpoint};

impl Worker {
  /// Runs the launches of each turn, then the turn-end checkpoint, until a checkpoint finishes the turn. A fresh run
  /// and a re-attached run both take their turns through here, so a re-attached run's turn ends at the same checkpoint.
  /// `recovered` is the dead process's refusal episode a re-attach rebuilt; the first turn seeds it, later turns
  /// start a fresh episode.
  pub(super) async fn run_turns<P: RunProcess>(
    &self,
    process: &mut P,
    sink: &Arc<RunSink>,
    option: &BackendOption,
    recovered: Option<RecoveredRefusal>,
  ) -> anyhow::Result<()> {
    let lifecycle = self.features.hooks.lifecycle_for(&option.backend_type)?;
    let mut held = self.held_native_id.clone();
    let mut recovered = recovered;
    loop {
      {
        let mut retry = self.refusal.lock().await;
        match recovered.take() {
          Some(recovered) => {
            *retry = RefusalRetry::recovered(
              recovered.state,
              recovered.pre_fork_session_id,
              recovered.refused_now.then_some(recovered.dead_refusal).flatten(),
              recovered.attempt_output,
            );
          }
          None => retry.reset(),
        }
      }
      let mut context = self.launch_context(option, lifecycle.as_ref(), sink)?;
      context.held_native_id = held;
      run_launches(
        &context,
        lifecycle.as_ref(),
        process,
        || self.thread_native_id(lifecycle.as_ref()),
        |relays| self.relays.store(relays, Ordering::Release),
      )
      .await?;
      let exit_code = self
        .last
        .lock()
        .expect("last process mutex is not poisoned")
        .as_ref()
        .context("the run ended without a process")?
        .exit_code;
      let native_id =
        native_session::native_session_id(&self.features, &self.raw_log_path(), option).await?;
      let meta = self
        .session_meta
        .as_ref()
        .context("a task run with a backend option needs its session metadata")?
        .lock()
        .expect("the session metadata mutex is not poisoned")
        .clone();
      let checkpoint = turn_hooks::checkpoint(
        &self.features,
        &self.completion,
        &self.session_id,
        &self.thread_id,
        &meta,
        i64::from(exit_code),
        native_id.is_some(),
      )
      .await?;
      match checkpoint {
        Checkpoint::Finish => return Ok(()),
        Checkpoint::Continue(prompt) => {
          *self.turn_prompt.lock().expect("turn prompt mutex is not poisoned") = Some(prompt);
          held = native_id;
        }
      }
    }
  }
}
