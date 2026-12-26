//! The batching delay on a child report's parent wake.
//!
//! A stored report that would start a turn of an idle parent waits while another direct child still
//! runs, so the reports that land inside the window claim one turn. The first held report sets the
//! deadline; a report that finds no sibling running, or any other dispatch of the parent, ends the
//! hold early. The report stays an ordinary pending input throughout: it still blocks close and
//! archive, a restart dispatches it through boot recovery, and a hold whose dispatch fails goes
//! through the wake retry. A parent driven by a sequence controller keeps immediate timing.

use std::time::Duration;

use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::{ChatEvent, StoreError, StoreResult};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::Dispatcher;

/// The longest a held report waits for sibling reports to join its parent's turn.
const CHILD_REPORT_BATCH_DELAY: Duration = Duration::from_secs(120);

impl Dispatcher {
  /// Decide whether pending inputs should start a run, and ask the executor when one is available.
  /// The decision takes every pending input, so it also ends the session's hold.
  pub async fn dispatch_pending(&self, session_id: &str) -> StoreResult<Value> {
    // Detach this batch before reading inputs so a later report can arm its own deadline.
    let hold =
      self.report_holds.lock().expect("report hold map is not poisoned").remove(session_id);
    let result = self.dispatch_inputs(session_id).await;
    if let Some(done) = hold
      && result.is_ok()
    {
      let _ = done.send(());
    }
    result
  }

  /// Hold `report`'s wake to `parent_id` while a sibling run is live, and answer whether it is held.
  /// The first held report arms the parent's timer; later reports leave its deadline alone.
  pub(super) async fn hold_report_wake(
    &self,
    parent_id: &str,
    report: &ChatEvent,
  ) -> StoreResult<bool> {
    let deadline = Instant::now() + CHILD_REPORT_BATCH_DELAY;
    if !self.report_hold_applies(parent_id, report).await? {
      return Ok(false);
    }
    let child_id = report
      .get(event_types::CHILD_SESSION_ID)
      .and_then(CompactValue::as_str)
      .unwrap_or_default()
      .to_string();
    let mut holds = self.report_holds.lock().expect("report hold map is not poisoned");
    if holds.contains_key(parent_id) {
      return Ok(true);
    }
    let (done, completion) = oneshot::channel();
    holds.insert(parent_id.to_string(), done);
    drop(holds);
    let dispatcher = self.clone();
    let parent_id = parent_id.to_string();
    let stop = self.features.services.startup_stop.clone();
    tokio::spawn(async move {
      tokio::select! {
        () = tokio::time::sleep_until(deadline) => {}
        () = stop.cancelled() => return,
        result = completion => {
          // A failed or cancelled early dispatch drops the sender before claiming the report.
          if result.is_err() {
            dispatcher.retry_parent_wake(&parent_id, &child_id, "child_report_hold");
          }
          return;
        }
      }
      if let Err(error) = dispatcher.dispatch_pending(&parent_id).await {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %child_id,
          parent = %parent_id,
          wake = "child_report_hold",
          error = %format!("{error:#}"),
          "parent_wake_failed"
        );
        dispatcher.retry_parent_wake(&parent_id, &child_id, "child_report_hold");
      }
    });
    Ok(true)
  }

  /// Whether `report`'s wake waits: the parent is idle, another direct child still runs, and no
  /// sequence drives the parent. The decisive checks run before the controller
  /// scan, which can read a sequence's files.
  async fn report_hold_applies(&self, parent_id: &str, report: &ChatEvent) -> StoreResult<bool> {
    if self.session_has_consuming_run(parent_id)? {
      return Ok(false);
    }
    let Some(child_id) = report.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str)
    else {
      return Ok(false);
    };
    if !self.sibling_child_runs(parent_id, child_id)? {
      return Ok(false);
    }
    let parent_meta = self.store.load_task_meta(parent_id).await?;
    Ok(!self.sequence_driven(&parent_meta).await?)
  }

  /// Whether a sequence controller drives `meta`: it owns the session, holds its trigger inputs,
  /// or one of its runs is a sequence step.
  async fn sequence_driven(&self, meta: &SessionMetadata) -> StoreResult<bool> {
    if self.features.hooks.sequence_owns_session(meta) {
      return Ok(true);
    }
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    for controller in self.features.hooks.sequence_controllers() {
      if controller
        .holds_trigger_inputs(&cfg, meta)
        .map_err(|error| StoreError::new(format!("{error:#}")))?
      {
        return Ok(true);
      }
    }
    Ok(self.store.list_run_records_sync(&meta.id)?.iter().any(|run| run.sequence_ref.is_some()))
  }

  /// Whether `session_id` has a run a dispatch would consume: one live, or one queued for launch.
  /// The scan mirrors `dispatch_inputs`'s run classification.
  fn session_has_consuming_run(&self, session_id: &str) -> StoreResult<bool> {
    let facts = self.store.node_state(session_id)?;
    for run in self.store.list_run_records_sync(session_id)? {
      if facts.runs.terminal_outcome(&run.id)?.is_some() {
        continue;
      }
      if self.store.skip_foreign_run(session_id, &run)? {
        continue;
      }
      if run.pid.is_some() {
        return Ok(true);
      }
      if facts.runs.stop_requested(&run.id, None) || run.sequence_ref.is_some() {
        continue;
      }
      return Ok(true);
    }
    Ok(false)
  }

  /// Whether a direct child of `parent_id` other than `reporting_child` has a live run.
  fn sibling_child_runs(&self, parent_id: &str, reporting_child: &str) -> StoreResult<bool> {
    for child_id in self.store.child_ids(parent_id)? {
      if child_id == reporting_child {
        continue;
      }
      let facts = self.store.node_state(&child_id)?;
      for run in self.store.list_run_records_sync(&child_id)? {
        if run.pid.is_none()
          || facts.runs.terminal_outcome(&run.id)?.is_some()
          || self.store.skip_foreign_run(&child_id, &run)?
        {
          continue;
        }
        return Ok(true);
      }
    }
    Ok(false)
  }
}
