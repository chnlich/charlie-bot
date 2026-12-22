use std::panic::Location;
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::lock::lock;

/// Proof that the caller owns this store's tree-wide control lock.
///
/// The guard is intentionally not cloneable. Locked operations accept it by reference and never
/// acquire the lock again, so control-event writes cannot recurse through the lock.
pub struct ControlGuard {
  pub(crate) store_id: Uuid,
  holder: Holder,
  _guard: OwnedMutexGuard<()>,
}

/// The source position that took the lock, or `None` while the lock is free.
type Holder = Arc<StdMutex<Option<&'static Location<'static>>>>;

impl Drop for ControlGuard {
  /// Clears the holder while the mutex is still held, so a clear never removes the next holder's position.
  fn drop(&mut self) {
    *lock(&self.holder, "control holder mutex") = None;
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
      let guard = mutex.lock_owned().await;
      *lock(&holder, "control holder mutex") = Some(caller);
      ControlGuard { store_id, holder, _guard: guard }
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
}
