//! Taking a run's write lock. The lock itself and its place in the order are [`crate::lock_order`].

use std::sync::Arc;

use tokio::sync::OwnedMutexGuard;

use crate::lock_order::{Rank, RunGuard};
use crate::{ControlGuard, Store, StoreError, StoreResult};

impl Store {
  /// Take the write lock of one run record. It comes before the control lock and before any metadata lock.
  pub async fn run_lock(&self, session_id: &str, run_id: &str) -> RunGuard {
    let key = (session_id.to_string(), run_id.to_string());
    self.control.order().check(Rank::Run);
    let guard = self.run_locks.lock_of(&key).lock_owned().await;
    RunGuard::new(self.control.order(), key, guard)
  }

  /// Bind a new record to the lock reserved before control. An existing reservation for the
  /// same id must belong to this caller. Never replace a lock another writer can still use.
  pub(crate) fn reserve_registration(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<()> {
    let key = (session_id.to_string(), run_id.to_string());
    if self.control.order().holds_run(&key) {
      return Ok(());
    }
    let reserved = OwnedMutexGuard::mutex(&guard.registration);
    let lock = self.run_locks.lock_or_insert(&key, || Arc::clone(reserved));
    if !Arc::ptr_eq(&lock, reserved) {
      return Err(StoreError::conflict(vec![format!("run {run_id} is already reserved")]));
    }
    Ok(())
  }

  /// The run lock for a writer that already holds the control lock: `None` when the task holds it already, else the
  /// lock if it is free. It never waits, so it cannot deadlock; a busy lock refuses the write.
  pub(crate) fn run_lock_under_control(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Option<RunGuard>> {
    let key = (session_id.to_string(), run_id.to_string());
    if self.control.order().holds_run(&key) {
      return Ok(None);
    }
    let lock = self.run_locks.lock_of(&key);
    if Arc::ptr_eq(&lock, OwnedMutexGuard::mutex(&guard.registration)) {
      return Ok(None);
    }
    let guard = lock.try_lock_owned().map_err(|_| {
      StoreError::conflict(vec![format!("run {run_id} is being written; try again")])
    })?;
    Ok(Some(RunGuard::new(self.control.order(), key, guard)))
  }
}
