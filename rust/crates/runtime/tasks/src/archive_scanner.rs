//! The TTL scanner: the service that archives each due `ttl` session as the server, once its subtree is idle.

use std::sync::{Arc, Mutex};

use anyhow::Context;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_registry::context::StartupStop;
use charliebot_registry::wiring::{Phase, Service, ServiceContext, cancel_and_wait};
use charliebot_registry::{FeatureContext, Registry, RegistryError};
use charliebot_store::metadata::SessionStatus;
use charliebot_store::{Store, StoreError, StoreResult};
use futures_util::future::BoxFuture;
use tokio::task::JoinHandle;

use crate::completion::{ArchiveAuthority, TaskCompletion};
use crate::session_archive::{self, ArchiveMode, SCAN_INTERVAL, deadline_after, latest_activity, mode_of};

fn subtree_of(store: &Store, session_id: &str) -> StoreResult<Vec<String>> {
  let mut subtree = vec![session_id.to_string()];
  subtree.extend(store.descendant_ids(session_id)?);
  Ok(subtree)
}

/// One scanner round: archive each due active `ttl` session whose subtree is idle and has no unfinished work.
///
/// Deferred archives are expected and logged as `ttl_archive_deferred`; corrupt metadata and store failures stop the
/// round so the service's log records them.
pub async fn scan_once(features: &Arc<FeatureContext>) -> StoreResult<usize> {
  let config = features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
  let ttl_minutes = session_archive::ttl_minutes(&config);
  let completion = features.startup.require::<TaskCompletion>().map_err(|error| StoreError::new(error.to_string()))?;
  let active = features.store.list_sessions_readonly(SessionStatus::Active)?;
  let mut archived = 0;
  for meta in active {
    if mode_of(&meta)? != ArchiveMode::Ttl {
      continue;
    }
    let subtree = subtree_of(&features.store, &meta.id)?;
    let Some(activity) = latest_activity(&features.store, &subtree).await? else {
      return Err(StoreError::new(format!("ttl task {} has no run end or inbound activity", meta.id)));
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

/// The service that runs the TTL scanner while the server is ready.
#[derive(Default)]
pub struct SessionArchiveScanner {
  task: Mutex<Option<JoinHandle<()>>>,
}

impl Service for SessionArchiveScanner {
  fn name(&self) -> &'static str {
    "session_archive"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, context: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let stop = context.features.startup.stop();
      let features = Arc::clone(&context.features);
      *self.task.lock().expect("the scanner task lock is never poisoned") =
        Some(tokio::spawn(scan_loop(stop, features)));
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

async fn scan_loop(stop: StartupStop, features: Arc<FeatureContext>) {
  if !stop.ready().await {
    return;
  }
  loop {
    if let Err(error) = scan_once(&features).await {
      tracing::error!(error = %error, "session_archive_scan_error");
    }
    tokio::time::sleep(SCAN_INTERVAL).await;
  }
}

/// The one-shot scanner round a test or another service can call directly, wrapped in anyhow for service loops.
pub async fn scan_round(features: &Arc<FeatureContext>) -> anyhow::Result<usize> {
  scan_once(features).await.context("the ttl archive scanner round failed")
}

/// Register the TTL scanner service with the runtime tasks package.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.service(Arc::new(SessionArchiveScanner::default()))
}
