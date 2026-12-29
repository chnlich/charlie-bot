//! Taking a session's metadata lock, which stands last in [`crate::lock_order`].

use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::Store;
use crate::lock_order::{Held, Rank};

/// One session's metadata lock, held.
pub(crate) struct MetadataGuard {
  _held: Held,
  _guard: OwnedMutexGuard<()>,
}

impl Store {
  pub(crate) async fn lock_for(&self, session_id: &str) -> MetadataGuard {
    let lock = {
      let mut locks = self.metadata_locks.lock().expect("metadata lock map mutex is not poisoned");
      Arc::clone(locks.entry(session_id.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))))
    };
    let guard = lock.lock_owned().await;
    MetadataGuard { _held: self.control.order().hold(Rank::Metadata), _guard: guard }
  }
}
