//! Taking a run's write lock and the listener places' locks. The locks and their order are [`crate::lock_order`].

use std::collections::BTreeSet;
use std::sync::Arc;

use tokio::sync::OwnedMutexGuard;

use crate::lock_order::{PlaceGuard, Rank, RunGuard};
use crate::{ControlGuard, Store, StoreError, StoreResult};

/// The name under which [`Store::place_locks`] takes the lock of a session that receives places, with the session id
/// as its key. No listener platform has this name.
pub const RECEIVING_SESSION: &str = "session";

impl Store {
  /// Take the locks of the listener places `(platform, place key)`, in sorted order. Every operation that changes a
  /// place's listener file or lands an input for it holds the place's lock until it is done, its waits for the disk
  /// included. It comes before every other store lock, and one operation takes all its places in one call.
  /// An attach takes its target session's lock ([`RECEIVING_SESSION`]) in that call, and an elone its source's, so no
  /// place is on its way into a session while the elone moves the session's places.
  pub async fn place_locks<'a>(
    &self,
    places: impl IntoIterator<Item = (&'a str, &'a str)>,
  ) -> PlaceGuard {
    let keys: BTreeSet<(String, String)> =
      places.into_iter().map(|(platform, key)| (platform.to_string(), key.to_string())).collect();
    self.control.order().check(Rank::Place);
    let mut guards = Vec::new();
    for key in keys {
      guards.push(self.place_locks.lock_of(&key).lock_owned().await);
    }
    PlaceGuard::new(self.control.order(), guards)
  }

  /// Take the write lock of one run record. It comes before the control lock and before any metadata lock.
  pub async fn run_lock(&self, session_id: &str, run_id: &str) -> RunGuard {
    let key = (session_id.to_string(), run_id.to_string());
    self.control.order().check(Rank::Run);
    let guard = self.run_locks.lock_of(&key).lock_owned().await;
    RunGuard::new(self.control.order(), key, guard)
  }

  /// Whether another task holds the run lock. With a terminal fact and a record with no end, a finish is being
  /// recorded; without a holder, a crash left that state.
  pub fn run_finishing(&self, session_id: &str, run_id: &str) -> bool {
    let key = (session_id.to_string(), run_id.to_string());
    !self.control.order().holds_run(&key) && self.run_locks.lock_of(&key).try_lock().is_err()
  }

  /// Return once no finish of the session's unended runs is being recorded. A reader that decides on a finished run's
  /// record calls this before it takes the control lock.
  pub async fn await_finishes(&self, session_id: &str) -> StoreResult<()> {
    for run in self.list_run_records_sync(session_id)? {
      if run.ended_at.is_none() {
        drop(self.run_lock(session_id, &run.id).await);
      }
    }
    Ok(())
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
