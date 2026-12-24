use std::panic::Location;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::timefmt::duration_millis;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;
use uuid::Uuid;

use crate::lock::lock;

/// A wait for the lock or a hold of it above this writes one `slow_control_lock` line.
const SLOW_CONTROL_LOCK: Duration = Duration::from_secs(1);

/// Proof that the caller owns this store's tree-wide control lock.
///
/// The guard is intentionally not cloneable. Locked operations accept it by reference and never
/// acquire the lock again, so control-event writes cannot recurse through the lock.
pub struct ControlGuard {
  pub(crate) store_id: Uuid,
  holder: Holder,
  taken_at: &'static Location<'static>,
  wait: Duration,
  locked: Instant,
  /// `None` only while `drop` runs.
  guard: Option<OwnedMutexGuard<()>>,
}

/// The source position that took the lock, or `None` while the lock is free.
type Holder = Arc<StdMutex<Option<&'static Location<'static>>>>;

impl Drop for ControlGuard {
  /// Clears the holder while the mutex is still held, so a clear never removes the next holder's position, then
  /// releases the mutex before it writes the line, so no waiter waits on the log.
  fn drop(&mut self) {
    let hold = self.locked.elapsed();
    *lock(&self.holder, "control holder mutex") = None;
    drop(self.guard.take());
    if self.wait > SLOW_CONTROL_LOCK || hold > SLOW_CONTROL_LOCK {
      tracing::warn!(
        target: STORE_LOG_TARGET,
        location = format!("{}:{}", self.taken_at.file(), self.taken_at.line()),
        wait_ms = duration_millis(self.wait),
        hold_ms = duration_millis(hold),
        "slow_control_lock"
      );
    }
  }
}

pub(crate) struct ControlLock {
  store_id: Uuid,
  mutex: Arc<Mutex<()>>,
  holder: Holder,
}

impl ControlLock {
  pub(crate) fn new(store_id: Uuid) -> Self {
    Self { store_id, mutex: Arc::new(Mutex::new(())), holder: Holder::default() }
  }

  #[track_caller]
  pub(crate) fn lock(&self) -> impl Future<Output = ControlGuard> + Send + use<> {
    let caller = Location::caller();
    let (store_id, mutex, holder) =
      (self.store_id, Arc::clone(&self.mutex), Arc::clone(&self.holder));
    async move {
      let queued = Instant::now();
      let guard = mutex.lock_owned().await;
      let locked = Instant::now();
      *lock(&holder, "control holder mutex") = Some(caller);
      let wait = locked - queued;
      ControlGuard { store_id, holder, taken_at: caller, wait, locked, guard: Some(guard) }
    }
  }

  /// The source position that holds the lock now, as `<file>:<line>`.
  pub(crate) fn holder(&self) -> Option<String> {
    lock(&self.holder, "control holder mutex")
      .map(|caller| format!("{}:{}", caller.file(), caller.line()))
  }

  pub(crate) fn validate(&self, guard: &ControlGuard) -> Result<(), String> {
    if guard.store_id == self.store_id {
      Ok(())
    } else {
      Err("control guard belongs to another store".to_string())
    }
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::test_support::{RecordedEvents, install_events};

  use super::*;

  #[tokio::test]
  async fn the_holder_names_the_position_that_took_the_lock_until_the_guard_drops() {
    let control = ControlLock::new(Uuid::nil());
    assert_eq!(control.holder(), None);
    let (guard, line) = (control.lock().await, line!());
    assert_eq!(control.holder(), Some(format!("{}:{line}", file!())));
    drop(guard);
    assert_eq!(control.holder(), None);
  }

  #[tokio::test(start_paused = true)]
  async fn a_slow_wait_or_hold_logs_the_callers_position_and_a_fast_one_logs_nothing() {
    let events = RecordedEvents::default();
    let _capture = install_events(Arc::new(events.clone()));
    let control = ControlLock::new(Uuid::nil());
    let slow_lines = || {
      let mut lines = events.events();
      lines.retain(|line| line.get("message").is_some_and(|name| name == "slow_control_lock"));
      lines
    };

    let guard = control.lock().await;
    tokio::time::advance(SLOW_CONTROL_LOCK).await;
    drop(guard);
    assert_eq!(slow_lines().len(), 0, "a hold at the threshold writes no line");

    let (holder, holder_line) = (control.lock().await, line!());
    let (waiter, waiter_line) = (control.lock(), line!());
    let waiting = tokio::spawn(waiter);
    tokio::task::yield_now().await;
    tokio::time::advance(SLOW_CONTROL_LOCK * 2).await;
    drop(holder);
    drop(waiting.await.unwrap());

    let lines = slow_lines();
    assert_eq!(lines.len(), 2, "one line for the slow hold and one for the slow wait: {lines:?}");
    for (line, position, wait_ms, hold_ms) in
      [(&lines[0], holder_line, "0", "2000"), (&lines[1], waiter_line, "2000", "0")]
    {
      assert!(line["location"].contains(&format!("{}:{position}", file!())), "{line:?}");
      assert_eq!((line["wait_ms"].as_str(), line["hold_ms"].as_str()), (wait_ms, hold_ms));
    }
  }
}
