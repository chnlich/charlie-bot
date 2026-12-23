//! The lock and poison rule for the store's in-memory caches.

use std::sync::{Mutex, MutexGuard, TryLockError};

use charliebot_core::off_worker::off_worker;

/// Locks `mutex`, naming `what` in the panic that a poisoned lock raises.
///
/// A panic that abandoned a write may leave the guarded state half-written, so every later reader
/// must fail loud rather than serve it.
pub(crate) fn lock<'a, T>(mutex: &'a Mutex<T>, what: &str) -> MutexGuard<'a, T> {
  match mutex.try_lock() {
    Ok(guard) => guard,
    // The holder may be reading a whole log, so the wait leaves the runtime's workers free.
    Err(TryLockError::WouldBlock) => {
      off_worker(|| mutex.lock().unwrap_or_else(|_| panic!("{what} is not poisoned")))
    }
    Err(TryLockError::Poisoned(_)) => panic!("{what} is not poisoned"),
  }
}
