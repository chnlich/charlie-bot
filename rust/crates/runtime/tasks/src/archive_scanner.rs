//! The archive scanner: the service that archives each due `ttl` session as the server, once its subtree is idle, and
//! completes each self-archive whose reading hold has run out.

use std::sync::{Arc, Mutex};

use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::Late;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_store::metadata::{SessionMetadata, SessionStatus};
use charliebot_store::{Store, StoreError, StoreResult};
use futures_util::future::BoxFuture;
use tokio::task::JoinHandle;

use crate::completion::ArchiveAuthority;
use crate::reading_hold;
use crate::session_archive::{
  self, ArchiveMode, SCAN_INTERVAL, deadline_after, latest_activity, mode_of,
};
use crate::task_runtime::TaskRuntime;

fn subtree_of(store: &Store, session_id: &str) -> StoreResult<Vec<String>> {
  let mut subtree = vec![session_id.to_string()];
  subtree.extend(store.descendant_ids(session_id)?);
  Ok(subtree)
}

/// Complete a `self` session's close that the reading hold kept and that may now be due. It reads the folded node
/// facts, never the chat log, and the close takes the same path as a user's view.
async fn close_held_request(runtime: &TaskRuntime, meta: &SessionMetadata) -> StoreResult<bool> {
  if meta.has_unread || !reading_hold::user_approves(meta) {
    return Ok(false);
  }
  let store = &runtime.features.store;
  let facts = store.node_facts(&meta.id)?;
  let task = facts.task()?;
  if task.task_state != "open" || !task.page_handed_over || task.close_requests.is_empty() {
    return Ok(false);
  }
  drop(facts);
  runtime.completion.recheck_newest_close_requests(&meta.id).await?;
  Ok(store.task_state(&meta.id)? != "open")
}

/// One scanner round: archive each due active `ttl` session whose subtree is idle and has no unfinished work, and each
/// `self` session whose reading hold has run out.
///
/// Deferred archives are expected and logged as `ttl_archive_deferred`; corrupt metadata and store failures stop the
/// round so the service's log records them.
pub async fn scan_once(runtime: &TaskRuntime) -> StoreResult<usize> {
  let features = &runtime.features;
  let completion = &runtime.completion;
  let config = features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
  let ttl_minutes = session_archive::ttl_minutes(&config);
  let active = features.store.list_sessions_readonly(SessionStatus::Active)?;
  let mut archived = 0;
  for meta in active {
    if mode_of(&meta)? != ArchiveMode::Ttl {
      if close_held_request(runtime, &meta).await? {
        archived += 1;
      }
      continue;
    }
    let subtree = subtree_of(&features.store, &meta.id)?;
    let Some(activity) = latest_activity(&features.store, &subtree).await? else {
      return Err(StoreError::new(format!(
        "ttl task {} has no run end or inbound activity",
        meta.id
      )));
    };
    let deadline = deadline_after(activity, ttl_minutes)?;
    if UtcDateTime::now() <= deadline {
      continue;
    }
    let request_id = format!("ttl-archive-{}-{}", meta.id, deadline.to_str());
    match completion
      .archive_subtree(
        &meta.id,
        Some(&request_id),
        "archived after the ttl idle period",
        &[],
        &[],
        &ArchiveAuthority::Ttl,
      )
      .await
    {
      Ok(ids) if !ids.is_empty() => archived += 1,
      Ok(_) => {}
      Err(error @ StoreError::Conflict(_)) => {
        tracing::info!(session_id = %meta.id, error = %error, "ttl_archive_deferred");
      }
      Err(error) => return Err(error),
    }
  }
  Ok(archived)
}

/// The service that runs the archive scanner while the server is ready.
pub struct SessionArchiveScanner {
  runtime: Late<TaskRuntime>,
  task: Mutex<Option<JoinHandle<()>>>,
}

impl SessionArchiveScanner {
  /// The scanner over the task objects it archives through.
  pub fn new(runtime: Late<TaskRuntime>) -> Self {
    Self { runtime, task: Mutex::new(None) }
  }
}

impl Service for SessionArchiveScanner {
  fn name(&self) -> &'static str {
    "session_archive"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, _context: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let runtime = self.runtime.get();
      *self.task.lock().expect("the scanner task lock is never poisoned") =
        Some(tokio::spawn(scan_loop(runtime)));
      tracing::info!("session_archive_scanner_started");
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = self.task.lock().expect("the scanner task lock is never poisoned").take();
      if let Some(task) = task {
        cancel_and_wait(task).await?;
      }
      tracing::info!("session_archive_scanner_stopped");
      Ok(())
    })
  }
}

/// The periodic pass: each round archives the due sessions, then starts the held runs whose disk headroom has returned.
async fn scan_loop(runtime: Arc<TaskRuntime>) {
  if !runtime.features.services.startup_stop.ready().await {
    return;
  }
  loop {
    if let Err(error) = scan_once(&runtime).await {
      tracing::error!(error = %error, "session_archive_scan_error");
    }
    if let Err(error) = runtime.adapter.start_held_runs(UtcDateTime::now()).await {
      tracing::error!(error = %error, "held_run_pass_error");
    }
    tokio::time::sleep(SCAN_INTERVAL).await;
  }
}
