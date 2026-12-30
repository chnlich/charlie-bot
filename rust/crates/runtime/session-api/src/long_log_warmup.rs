//! The server-start read of the long live logs.
//!
//! A bootstrap needs a session's line count, and its usage route needs the usage fold. Both cover
//! the whole live log. A log of hundreds of megabytes takes seconds to read once its pages left the
//! page cache, and the first request after a restart would pay it. This service reads each long log
//! once, in the background. The store and the usage owner keep both results in memory and extend
//! them by the appended bytes, so a later request reads the log's end alone. A bootstrap that finds
//! no fold for a long log leaves the usage out and does not wait for the fold.

use std::cmp::Reverse;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use charliebot_services::Late;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_store::metadata::{SessionMetadata, SessionStatus};
use futures_util::future::BoxFuture;
use tokio::task::JoinHandle;

use crate::Handles;

/// The smallest log read at start, and the smallest one a bootstrap leaves unfolded while no fold
/// is kept. A first read on the running server takes about a second for a 60 MiB log, so a smaller
/// one stays within a second on the request.
pub(crate) const LONG_LOG_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) struct LongLogWarmupService {
  handles: Late<Handles>,
  task: Mutex<Option<JoinHandle<()>>>,
}

impl LongLogWarmupService {
  pub(crate) fn new(handles: Late<Handles>) -> Self {
    Self { handles, task: Mutex::new(None) }
  }
}

impl Service for LongLogWarmupService {
  fn name(&self) -> &'static str {
    "long_log_warmup"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, _context: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    let handles = self.handles.get();
    Box::pin(async move {
      let task = tokio::spawn(async move {
        if !handles.features.services.wait_deferred_reads().await {
          return;
        }
        if let Err(error) = warm_long_logs(handles, LONG_LOG_BYTES).await {
          tracing::error!(error = ?error, "long_log_warmup_failed");
        }
      });
      *self.task.lock().expect("the warmup task lock is never poisoned") = Some(task);
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = self.task.lock().expect("the warmup task lock is never poisoned").take();
      if let Some(task) = task {
        cancel_and_wait(task).await?;
      }
      Ok(())
    })
  }
}

/// Count the lines and fold the usage of each active session whose live log holds `min_bytes` or more, the most
/// recently written first. One session is read at a time, and a session that fails logs a warning and is skipped.
pub(crate) async fn warm_long_logs(handles: Arc<Handles>, min_bytes: u64) -> anyhow::Result<()> {
  let listing = Arc::clone(&handles);
  let sessions =
    tokio::task::spawn_blocking(move || long_log_sessions(&listing, min_bytes)).await??;
  let (started, count) = (Instant::now(), sessions.len());
  for meta in sessions {
    let handles = Arc::clone(&handles);
    let session_id = meta.id.clone();
    let read = tokio::task::spawn_blocking(move || {
      handles.features.store.get_chat_event_count_sync(&meta.id)?;
      handles.usage.resolve_session_usage(&meta.id, &meta)
    })
    .await?;
    if let Err(error) = read {
      tracing::warn!(session_id = %session_id, error = %error, "long_log_warmup_session_skipped");
    }
  }
  tracing::info!(
    sessions = count,
    elapsed_ms = started.elapsed().as_millis() as u64,
    "long_log_warmup_done"
  );
  Ok(())
}

fn long_log_sessions(handles: &Handles, min_bytes: u64) -> anyhow::Result<Vec<SessionMetadata>> {
  let store = &handles.features.store;
  let mut long = Vec::new();
  for meta in store.list_sessions_readonly(SessionStatus::Active)? {
    let Ok(log) = fs::metadata(store.chat_events_path(&meta.id)) else { continue };
    if log.len() >= min_bytes {
      long.push((log.modified()?, meta));
    }
  }
  long.sort_by_key(|(modified, _)| Reverse(*modified));
  Ok(long.into_iter().map(|(_, meta)| meta).collect())
}
