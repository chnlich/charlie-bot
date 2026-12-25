//! Runs that another home launched. A session store copied from another home keeps each run record's `charliebot_home`,
//! the home path of the server that registered the run. A server on a different home treats those runs as foreign: boot
//! recovery and dispatch neither reattach, drain, follow, review, report nor start them. Each foreign run is logged the
//! first time this process meets it. A record without the stamp belongs to the home that reads it.

use std::path::Path;

use charliebot_core::event_types;
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::process_home;
use serde_json::Value;

use crate::run_records::RunRecord;
use crate::{Store, StoreError, StoreResult};

impl Store {
  /// Stamps `run` with this store's home, the home path its processes name in `CHARLIEBOT_HOME`.
  pub(crate) fn stamp_run_home(&self, run: &mut RunRecord) -> StoreResult<()> {
    let home = self.cfg.charliebot_home.to_str().ok_or_else(|| {
      StoreError::new(format!(
        "the CharlieBot home {} is not UTF-8, so runs cannot name it",
        self.cfg.charliebot_home.display()
      ))
    })?;
    run.charliebot_home = Some(home.to_string());
    Ok(())
  }

  /// Whether another home launched `run`: its record names a home that is not this store's. A record written before the
  /// stamp existed names none, so it belongs to this home. A stamp naming a removed home is another home's.
  pub fn launched_under_other_home(&self, run: &RunRecord) -> StoreResult<bool> {
    let Some(named) = run.charliebot_home.as_deref() else {
      return Ok(false);
    };
    let home = &self.cfg.charliebot_home;
    let same = process_home::is_same_home(Path::new(named), home).map_err(|error| {
      StoreError::new(format!(
        "comparing the home of run {} with {}: {error}",
        run.id,
        home.display()
      ))
    })?;
    Ok(!same)
  }

  /// Both boot walks use the newest stamped run in the store's chronological listing.
  pub fn hold_foreign_session(&self, session_id: &str, runs: &[RunRecord]) -> StoreResult<bool> {
    let Some(owner) = runs.iter().rev().find(|run| run.charliebot_home.is_some()) else {
      return Ok(false);
    };
    if !self.launched_under_other_home(owner)? {
      return Ok(false);
    }
    let first = self
      .foreign_sessions
      .lock()
      .expect("foreign session set is not poisoned")
      .insert(session_id.to_string());
    if first {
      tracing::warn!(
        target: STORE_LOG_TARGET,
        session_id,
        run_id = %owner.id,
        run_home = ?owner.charliebot_home,
        "boot_held_foreign_session"
      );
    }
    Ok(true)
  }

  pub fn foreign_session_count(&self) -> usize {
    self.foreign_sessions.lock().expect("foreign session set is not poisoned").len()
  }

  /// Whether `run` is foreign, the test that the boot recovery and dispatch paths apply before they act on a run. The
  /// first time this process meets a foreign run, it is logged and counted (`foreign_run_count`).
  pub fn skip_foreign_run(&self, session_id: &str, run: &RunRecord) -> StoreResult<bool> {
    if !self.launched_under_other_home(run)? {
      return Ok(false);
    }
    let first = self
      .foreign_runs
      .lock()
      .expect("foreign run set is not poisoned")
      .insert((session_id.to_string(), run.id.clone()));
    if first {
      tracing::warn!(
        target: STORE_LOG_TARGET,
        session_id,
        run_id = %run.id,
        run_home = run.charliebot_home.as_deref().unwrap_or_default(),
        home = %self.cfg.charliebot_home.display(),
        "task_recovery_foreign_run"
      );
    }
    Ok(true)
  }

  /// How many distinct foreign runs this process has skipped.
  pub fn foreign_run_count(&self) -> usize {
    self.foreign_runs.lock().expect("foreign run set is not poisoned").len()
  }

  /// Whether a task-close fact names a foreign run among its runs. Its report then belongs to that run's home.
  pub fn close_names_foreign_run(&self, session_id: &str, close: &Value) -> StoreResult<bool> {
    let Some(run_ids) = close.get(event_types::RUN_IDS).and_then(Value::as_array) else {
      return Ok(false);
    };
    for run_id in run_ids.iter().filter_map(Value::as_str) {
      if let Some(run) = self.read_run_sync(session_id, run_id)?
        && self.skip_foreign_run(session_id, &run)?
      {
        return Ok(true);
      }
    }
    Ok(false)
  }
}
