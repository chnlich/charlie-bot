//! Take the control lock for operations that read the task-tree index.

use std::sync::atomic::Ordering;

use crate::{ControlGuard, Store, StoreResult};

/// The bound on index-warm retries while a caller queues for the control lock. Past it the
/// caller takes the plain lock: the index reads under the lock build the index or report its
/// state then, as they did before the warm existed.
const TREE_INDEX_WARM_RETRIES: usize = 3;

impl Store {
  /// Request a refresh before taking the lock for a subtree operation.
  #[track_caller]
  pub fn control_lock_after_tree_rebuild(
    &self,
  ) -> StoreResult<impl Future<Output = StoreResult<ControlGuard>> + Send + '_> {
    self.invalidate_tree_index();
    self.control_lock_after_tree_index()
  }

  /// Warm the index before queueing. A writer ahead of us can discard the snapshot or leave
  /// marks whose merge would wait for a background walk. Release the lock before retrying.
  ///
  /// A warm that fails does not keep the lock from being taken, and the retries are bounded:
  /// the index reads under the lock build the index or report its failure themselves, so a
  /// broken index settles the operation that needs it instead of every caller of this lock.
  #[track_caller]
  pub fn control_lock_after_tree_index(
    &self,
  ) -> StoreResult<impl Future<Output = StoreResult<ControlGuard>> + Send + '_> {
    let _ = self.tree_index();
    let first = self.control_lock();
    Ok(async move {
      let mut guard = first.await;
      for _ in 0..TREE_INDEX_WARM_RETRIES {
        if self.tree_index_ready() {
          break;
        }
        guard.release().await?;
        let warm_failed = self.tree_index().is_err();
        guard = self.control_lock().await;
        if warm_failed {
          break;
        }
      }
      Ok(guard)
    })
  }

  fn tree_index_ready(&self) -> bool {
    let slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    let Some(cached) = &slot.cached else { return false };
    let generation = self.task_tree_generation.load(Ordering::Acquire);
    // A retained snapshot applies its marks to a private copy without joining the flight.
    if cached.generation < generation {
      return self.tree_index_self.get().is_some();
    }
    !slot.has_pending_marks()
      && (self.tree_index_self.get().is_some()
        || cached.built_at.elapsed() < crate::task_tree::TREE_INDEX_TTL
        || crate::tree_index_hold::tree_index_age_held())
  }
}
