//! The archive scanner: the service that archives each due `ttl` session as the server, once its subtree is idle.

use std::sync::{Arc, Mutex};

use charliebot_core::event_types;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::Late;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_task::cancel_and_wait;
use charliebot_store::control_events::ACTOR_SYSTEM;
use charliebot_store::metadata::SessionStatus;
use charliebot_store::{Store, StoreError, StoreResult};
use futures_util::future::BoxFuture;
use serde_json::json;
use tokio::task::JoinHandle;

use crate::archive_gate;
use crate::completion::ArchiveAuthority;
use crate::session_archive::{
  self, ArchiveMode, SCAN_INTERVAL, deadline_after, latest_activity, mode_of,
};
use crate::task_runtime::TaskRuntime;

fn subtree_of(store: &Store, session_id: &str) -> StoreResult<Vec<String>> {
  let mut subtree = vec![session_id.to_string()];
  subtree.extend(store.descendant_ids(session_id)?);
  Ok(subtree)
}

/// One scanner round: archive each due active `ttl` session that `archive_gate::commit_gate` finds nothing to hold. A
/// `self` session never closes by elapsed time: its close waits for the user or for its own archive request.
///
/// A due session that only its own approved open plans and Remaining items hold gets one wake for each deadline that
/// passes, so it can settle them.
///
/// Deferred archives are expected and logged as `ttl_archive_deferred`; corrupt metadata and store failures stop the
/// round so the service's log records them.
///
/// A session that another home owns (`Store::hold_foreign_session`) is neither closed nor woken.
pub async fn scan_once(runtime: &TaskRuntime) -> StoreResult<usize> {
  let features = &runtime.features;
  let completion = &runtime.completion;
  let config = features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
  let ttl_minutes = session_archive::ttl_minutes(&config);
  let active = features.store.list_sessions_readonly(SessionStatus::Active)?;
  let mut archived = 0;
  for listed in active {
    if mode_of(&features.store, &listed)? != ArchiveMode::Ttl {
      continue;
    }
    // The close is decided from the file: a listed row can lag an edit another process made.
    let Some(meta) = features.store.read_metadata_fresh(&listed.id)? else { continue };
    if meta.status != SessionStatus::Active || mode_of(&features.store, &meta)? != ArchiveMode::Ttl
    {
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
    // The close reports to the parent and the settle wake starts a run, so another home's session gets neither.
    let runs = features.store.list_run_records_sync(&meta.id)?;
    if features.store.hold_foreign_session(&meta.id, &runs)? {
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
        if let StoreError::Conflict(blockers) = &error {
          wake_to_settle(runtime, &meta.id, deadline, blockers).await?;
        }
      }
      Err(error) => return Err(error),
    }
  }
  Ok(archived)
}

/// Wake `session_id` when every blocker of its due close is one of its own approved open plans or Remaining items. The
/// input id names the session and the deadline, so a repeated round or a restarted server admits nothing new. The run
/// the wake starts moves the idle clock, so work that stays open brings the next wake one idle period later.
async fn wake_to_settle(
  runtime: &TaskRuntime,
  session_id: &str,
  deadline: UtcDateTime,
  blockers: &[String],
) -> StoreResult<()> {
  let holds = archive_gate::session_holds(&runtime.features, session_id).await?;
  let settle = holds.settle_lines(session_id);
  if settle.is_empty() || !blockers.iter().all(|blocker| settle.contains(blocker)) {
    return Ok(());
  }
  let mut message =
    "Your session passed its idle close date and stays open because of the work below.".to_string();
  if !holds.plans.is_empty() {
    message.push_str(&format!(
      "\n\nApproved plans:\n{}\nSettle each plan with `charliebot plan close`. When a plan waits for the user, store \
       that question as a Waiting on you item with `charliebot web status set` instead.",
      holds.plans.join("\n")
    ));
  }
  if !holds.remaining.is_empty() {
    message.push_str(&format!(
      "\n\nRemaining items:\n- {}\nFor each item: finish it; hand it to the user as a Waiting on you item when it needs \
       the user; register a trigger when it waits on a job, a host or a time; or drop it from the list with \
       `charliebot web status set` when it no longer applies.",
      holds.remaining.join("\n- ")
    ));
  }
  let input_id = format!("ttl-settle-wake-{session_id}-{}", deadline.to_str());
  let fields = json!({ (event_types::INPUT_ID): input_id });
  match runtime
    .dispatch
    .admit_input(session_id, event_types::SCHEDULED_TRIGGER, &message, ACTOR_SYSTEM, fields)
    .await
  {
    Ok(_) => {}
    // The user or an agent archived the session after the gate read it.
    Err(StoreError::Archived(_)) => return Ok(()),
    Err(error) => return Err(error),
  }
  runtime.dispatch.dispatch_pending(session_id).await?;
  Ok(())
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
  // A round lists the sessions, which builds the task-tree index; the port does not wait for it.
  if !runtime.features.services.wait_port_open().await {
    return;
  }
  // The held runs that a restart left are dispatch, so they do not wait with the first scan.
  start_held_runs(&runtime).await;
  if !runtime.features.services.wait_deferred_reads().await {
    return;
  }
  // No round archives before the stored archive modes are aligned; after a failed reconcile none does.
  let aligned = runtime.features.store.archive_alignment.wait().await;
  loop {
    if aligned && let Err(error) = scan_once(&runtime).await {
      tracing::error!(error = %error, "session_archive_scan_error");
    }
    start_held_runs(&runtime).await;
    tokio::time::sleep(SCAN_INTERVAL).await;
  }
}

async fn start_held_runs(runtime: &TaskRuntime) {
  if let Err(error) = runtime.adapter.start_held_runs(UtcDateTime::now()).await {
    tracing::error!(error = %error, "held_run_pass_error");
  }
}
