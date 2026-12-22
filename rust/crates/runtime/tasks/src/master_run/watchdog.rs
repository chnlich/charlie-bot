use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::Context;
use charliebot_agents::transport::identity::ProcessIdentity;
use charliebot_agents::transport::kill::GroupOwner;
use charliebot_agents::transport::silence::{self, SilenceWatch};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::RuntimeHooks;
use charliebot_services::hooks::FeatureContext;

use crate::master_state::MasterResumeRecord;
use crate::run_support::resumed_turn_watch;

pub(super) fn resumed_turn_watch_for_manager(
  registry: &RuntimeHooks,
  option: &BackendOption,
  cfg: &CharlieBotConfig,
  log_dir: &Path,
  working_directory: &Path,
  record: &MasterResumeRecord,
) -> anyhow::Result<Option<Arc<SilenceWatch>>> {
  resumed_turn_watch(
    registry,
    option,
    cfg,
    log_dir,
    working_directory,
    record.native_session_id.as_deref(),
    SystemTime::from(record.started_at.into_inner()),
  )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn recover_final_stdout_for_manager<C>(
  watch_option: &Option<Arc<SilenceWatch>>,
  record: &MasterResumeRecord,
  registry: Arc<RuntimeHooks>,
  option: &BackendOption,
  cfg: &CharlieBotConfig,
  log_dir: &Path,
  features: &FeatureContext,
  session_id: &str,
  run_id: &str,
  is_alive: &(dyn Fn() -> bool + Send + Sync),
  is_cancelled: C,
) -> anyhow::Result<Option<String>>
where
  C: Fn() -> bool + Copy,
{
  loop {
    let recover_silence = watch_option.clone();
    charliebot_agents::transport::final_stdout::recover(
      registry.clone(),
      Some(option),
      cfg,
      log_dir,
      is_alive,
      || {
        is_cancelled()
          || recover_silence
            .as_ref()
            .is_some_and(|watch| !watch.keeps_running(true) && watch.confirm_end().is_some())
      },
      charliebot_agents::transport::follow::TAIL_POLL_INTERVAL,
    )
    .await?;

    if !is_alive() {
      return Ok(None);
    }
    let Some(active_watch) = watch_option.as_ref() else { return Ok(None) };
    if active_watch.confirm_end().is_none() {
      return Ok(None);
    }
    if let Some(message) = end_if_silent(
      watch_option,
      record,
      features,
      &option.backend_type,
      session_id,
      run_id,
      is_alive,
      is_cancelled,
      false,
    )
    .await?
    {
      return Ok(Some(message));
    }
    if active_watch.end().message().is_none() {
      continue;
    }
    return Ok(None);
  }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn end_if_silent<C>(
  watch: &Option<Arc<SilenceWatch>>,
  record: &MasterResumeRecord,
  features: &FeatureContext,
  backend_type: &str,
  session_id: &str,
  run_id: &str,
  is_alive: &(dyn Fn() -> bool + Send + Sync),
  is_cancelled: C,
  progress_confirmed: bool,
) -> anyhow::Result<Option<String>>
where
  C: Fn() -> bool,
{
  let message = watch
    .as_ref()
    .and_then(|watch| if progress_confirmed { watch.end().message() } else { watch.confirm_end() });
  let Some(message) = message else { return Ok(None) };
  if is_cancelled() || features.store.run_has_terminal_outcome(session_id, run_id)? {
    return Ok(None);
  }
  let pid = record.pid.context("a silent resumed manager run has no recorded pid")?;
  let identity = ProcessIdentity { pid, pid_start: record.pid_start.clone() };
  let serve = features.hooks.serve_transport(backend_type);
  let home = features.config.get()?.charliebot_home.clone();
  match silence::terminate_silent_turn(
    &identity,
    GroupOwner::Record(&home),
    || is_alive() && !is_cancelled(),
    serve.as_deref(),
  )
  .await
  {
    Ok(true) => Ok(Some(message)),
    Ok(false) => Ok(None),
    Err(error) => {
      tracing::error!(
        target: "charliebot_tasks",
        session_id,
        run_id,
        error = %error,
        "master_cc_silence_termination_failed"
      );
      Ok(Some(format!("{message}; termination failed: {error:#}")))
    }
  }
}
