//! The handler runs that a crash of the server or the host cut off. A handler run lives in the server process, so a
//! slot that reads `running` at the server start belongs to a run that no longer exists.

use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_store::metadata::{LAST_RUN_STATUS, LAST_SCHEDULED_RUN};
use serde_json::json;

use super::{CronScheduler, task_slot_string};
use crate::backup;
use crate::config::ScheduledTaskConfig;
use crate::error_chain::chain_text;
use crate::fire_runs::FireRunKind;
use crate::loader;

impl CronScheduler {
  /// Records each cut handler run as failed, with one error row in the bound session, which turns unread and wakes; a cut backup
  /// also sends the host owner a DM. The job is not run again. The server start calls this before the first tick. A task
  /// that cannot be read or written is logged, and the others are still recorded.
  pub(crate) async fn fail_cut_handler_runs(&self) {
    let snapshot = self
      .features
      .config
      .get()
      .map_err(anyhow::Error::from)
      .and_then(|cfg| loader::load_snapshot(&self.features, &cfg));
    let tasks = match snapshot {
      Ok(snapshot) => snapshot.tasks,
      Err(error) => {
        tracing::error!(error = %chain_text(&self.features, &error), "scheduler_cut_run_error");
        return;
      }
    };
    for task in tasks.iter().filter(|task| task.handler.is_some() && task.session_id.is_some()) {
      if let Err(error) = self.fail_cut_run(task).await {
        tracing::error!(task = %task.name, error = %chain_text(&self.features, &error), "scheduler_cut_run_error");
      }
    }
  }

  async fn fail_cut_run(&self, task: &ScheduledTaskConfig) -> anyhow::Result<()> {
    let session = self.bound_session(task).await?;
    // A run-now can reach the server before this pass does. Its run is in flight, not cut.
    if task_slot_string(&session, &task.name, LAST_RUN_STATUS).as_deref() != Some("running")
      || self.fire_runs.is_running(FireRunKind::Handler, &task.name)
    {
      return Ok(());
    }
    let started = task_slot_string(&session, &task.name, LAST_SCHEDULED_RUN)
      .ok_or_else(|| anyhow::anyhow!("a running slot holds no run time"))?;
    // "at or before": a fire skipped while the run was in flight moved the stored time past its start.
    let content = format!(
      "scheduled task '{}' failed: its run that started at or before {started} was cut off when the server or its host \
       stopped. It is not run again by itself.",
      task.name
    );
    self
      .features
      .store
      .persist_and_broadcast(
        &session.id,
        json!({"type": event_types::ASSISTANT_ERROR, "content": content}),
      )
      .await?;
    self.update_status(&session.id, &task.name, "failed").await?;
    // After the status write, so a later start, which no longer finds `running`, sends no second DM. On a task of its
    // own, so the server start does not wait on the chat platform.
    if task.handler.as_deref() == Some(backup::HANDLER_NAME) {
      let features = Arc::clone(&self.features);
      let started = started.clone();
      tokio::spawn(async move { backup::notify_cut(&features, &started).await });
    }
    self.features.store.mark_unread(&session.id).await?;
    let input_id = format!("cut-run:{}:{started}", task.name);
    self.wake_once(&session.id, &task.name, &content, &input_id, &content).await
  }
}
