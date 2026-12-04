use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde_json::Value;

use crate::transport::silence::SilenceWatch;
use crate::transport::{follow, silence};
use charliebot_registry::backend::{ServeTransport, TransportKind};
use charliebot_store::run_records::RAW_LOG_NAME;

use super::{ActiveProcess, AgentRunner};

pub(super) async fn supervise_serve_turn<F, T, C>(
  future: F,
  raw_path: &Path,
  active: &Arc<ActiveProcess>,
  serve: Arc<dyn ServeTransport>,
  cancelled: C,
) -> Result<(T, Option<String>)>
where
  F: Future<Output = T>,
  C: Fn() -> bool,
{
  silence::supervise_serve_turn(
    future,
    silence::raw_log_watch(raw_path, SystemTime::now()),
    active.identity.clone(),
    serve,
    || active.exit.borrow().is_none() && !active.detached.load(std::sync::atomic::Ordering::Acquire),
    cancelled,
  )
  .await
}

pub(super) fn check_serve_silence<T, E: std::fmt::Display>(
  run_result: &std::result::Result<T, E>,
  silence_message: Option<String>,
) -> std::result::Result<(), silence::SilentTurnError> {
  let Some(message) = silence_message else { return Ok(()) };
  match run_result {
    Err(error) => Err(silence::SilentTurnError(format!("{message}; Serve turn cleanup failed: {error:#}"))),
    Ok(_) => Err(silence::SilentTurnError(message)),
  }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn follow_raw_log<T, H, Fut, L>(
  runner: &AgentRunner,
  active: &Arc<ActiveProcess>,
  raw_path: &Path,
  cursor_path: &Path,
  post_result_timeout: Duration,
  buffer_limit: usize,
  translate: &mut T,
  handle_event: &mut H,
  is_alive: L,
) -> Result<()>
where
  T: FnMut(Value) -> Result<Vec<Value>>,
  H: FnMut(Value) -> Fut,
  Fut: Future<Output = io::Result<()>>,
  L: Fn() -> bool,
{
  let watch = silence::raw_log_watch(raw_path, SystemTime::now());
  let followed = follow::tail_follow_events_with_silence(
    raw_path,
    translate,
    handle_event,
    Some(Arc::clone(&watch)),
    || is_alive() && !runner.terminated.load(std::sync::atomic::Ordering::Acquire),
    Some(cursor_path),
    0,
    post_result_timeout,
    buffer_limit,
    follow::TAIL_POLL_INTERVAL,
  )
  .await;
  if let Some(message) = watch.end().message() {
    let ended = silence::terminate_confirmed_silent_turn(
      &message,
      &active.identity,
      || {
        !runner.terminated.load(std::sync::atomic::Ordering::Acquire)
          && !active.detached.load(std::sync::atomic::Ordering::Acquire)
          && active.exit.borrow().is_none()
      },
      None,
    )
    .await?;
    if ended {
      runner.clear_active(active);
      anyhow::bail!(silence::SilentTurnError(message));
    }
  }
  followed?;
  Ok(())
}

pub(super) async fn new_final_stdout_watch(
  runner: &AgentRunner,
  log_dir: &Path,
  working_directory: &Path,
) -> Result<Option<Arc<SilenceWatch>>> {
  let started_at = SystemTime::now();
  let (session_store, session_store_model) = {
    let backend = runner.backend.lock().await;
    (backend.session_store()?, backend.session_store_model().map(str::to_string))
  };
  silence::turn_watch(
    TransportKind::FinalStdout,
    &log_dir.join(RAW_LOG_NAME),
    session_store,
    runner.launch.resume_session_id.as_deref(),
    working_directory,
    session_store_model.as_deref(),
    started_at,
  )
}

pub(super) async fn wait_final_stdout(
  runner: &AgentRunner,
  active: &Arc<ActiveProcess>,
  watch: Option<Arc<SilenceWatch>>,
) -> Result<()> {
  let process_running = {
    let active = Arc::clone(active);
    move || active.exit.borrow().is_none() && !active.detached.load(std::sync::atomic::Ordering::Acquire)
  };
  let running = silence::judged_alive(watch.clone(), || {
    process_running() && !runner.terminated.load(std::sync::atomic::Ordering::Acquire)
  });
  let silence_message = loop {
    while running() {
      tokio::time::sleep(follow::TAIL_POLL_INTERVAL).await;
    }
    let message = watch.as_ref().and_then(|watch| watch.confirm_end());
    let Some(message) = message else {
      if process_running() && !runner.terminated.load(std::sync::atomic::Ordering::Acquire) {
        continue;
      }
      break None;
    };
    if runner.terminated.load(std::sync::atomic::Ordering::Acquire)
      || active.detached.load(std::sync::atomic::Ordering::Acquire)
    {
      break None;
    }
    if silence::terminate_confirmed_silent_turn(&message, &active.identity, &process_running, None).await? {
      break Some(message);
    }
    if process_running() {
      continue;
    }
    break None;
  };
  if let Some(message) = silence_message {
    runner.clear_active(active);
    anyhow::bail!(silence::SilentTurnError(message));
  }
  Ok(())
}
