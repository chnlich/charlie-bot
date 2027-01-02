use std::fmt::Display;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::runner::active::ActiveProcess;
use crate::transport::kill::GroupOwner;
use crate::transport::silence::{SilenceWatch, SilentTurnError, TurnWatchSpec};
use crate::transport::{follow, silence};
use charliebot_services::backend::{AgentBackend, ServeTransport, TransportKind};
use charliebot_services::output_keys::KeyRecorder;
use charliebot_store::run_records::RAW_LOG_NAME;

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
    GroupOwner::Spawned,
    serve,
    || active.exit.borrow().is_none() && !active.detached.load(Ordering::Acquire),
    cancelled,
  )
  .await
}

pub(super) fn check_serve_silence<T, E: Display>(
  run_result: &std::result::Result<T, E>,
  silence_message: Option<String>,
) -> std::result::Result<(), SilentTurnError> {
  let Some(message) = silence_message else { return Ok(()) };
  match run_result {
    Err(error) => Err(SilentTurnError(format!("{message}; Serve turn cleanup failed: {error:#}"))),
    Ok(_) => Err(SilentTurnError(message)),
  }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn follow_raw_log<T, H, Fut, L>(
  terminated: &AtomicBool,
  clear: impl Fn(),
  active: &Arc<ActiveProcess>,
  raw_path: &Path,
  cursor_path: &Path,
  recorder: Option<&KeyRecorder>,
  post_result_timeout: Duration,
  buffer_limit: usize,
  no_output_limit: Option<Duration>,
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
  let watch = match no_output_limit {
    Some(limit) => silence::acp_raw_log_watch(raw_path, SystemTime::now(), limit),
    None => silence::raw_log_watch(raw_path, SystemTime::now()),
  };
  let followed = follow::tail_follow_events_with_silence(
    raw_path,
    translate,
    handle_event,
    Some(Arc::clone(&watch)),
    || is_alive() && !terminated.load(Ordering::Acquire),
    Some(cursor_path),
    recorder,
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
      GroupOwner::Spawned,
      || {
        !terminated.load(Ordering::Acquire)
          && !active.detached.load(Ordering::Acquire)
          && active.exit.borrow().is_none()
      },
      None,
    )
    .await?;
    if ended {
      clear();
      anyhow::bail!(SilentTurnError(message));
    }
  }
  followed?;
  Ok(())
}

pub(super) async fn new_final_stdout_watch(
  backend: &Mutex<Box<dyn AgentBackend>>,
  resume_session_id: Option<&str>,
  log_dir: &Path,
  working_directory: &Path,
) -> Result<Option<Arc<SilenceWatch>>> {
  let started_at = SystemTime::now();
  let (session_store, session_store_model) = {
    let backend = backend.lock().await;
    (backend.session_store()?, backend.session_store_model().map(str::to_string))
  };
  silence::turn_watch(TurnWatchSpec {
    transport: TransportKind::FinalStdout,
    raw_log: &log_dir.join(RAW_LOG_NAME),
    store: session_store,
    native_session_id: resume_session_id,
    working_directory,
    model: session_store_model.as_deref(),
    started_at,
    snapshot_existing: true,
  })
}

pub(super) async fn wait_final_stdout(
  terminated: &AtomicBool,
  clear: impl Fn(),
  active: &Arc<ActiveProcess>,
  watch: Option<Arc<SilenceWatch>>,
) -> Result<()> {
  let process_running = {
    let active = Arc::clone(active);
    move || active.exit.borrow().is_none() && !active.detached.load(Ordering::Acquire)
  };
  let running = silence::judged_alive(watch.clone(), || {
    process_running() && !terminated.load(Ordering::Acquire)
  });
  let silence_message = loop {
    while running() {
      tokio::time::sleep(follow::TAIL_POLL_INTERVAL).await;
    }
    let message = watch.as_ref().and_then(|watch| watch.confirm_end());
    let Some(message) = message else {
      if process_running() && !terminated.load(Ordering::Acquire) {
        continue;
      }
      break None;
    };
    if terminated.load(Ordering::Acquire) || active.detached.load(Ordering::Acquire) {
      break None;
    }
    if silence::terminate_confirmed_silent_turn(
      &message,
      &active.identity,
      GroupOwner::Spawned,
      &process_running,
      None,
    )
    .await?
    {
      break Some(message);
    }
    if process_running() {
      continue;
    }
    break None;
  };
  if let Some(message) = silence_message {
    clear();
    anyhow::bail!(SilentTurnError(message));
  }
  Ok(())
}
