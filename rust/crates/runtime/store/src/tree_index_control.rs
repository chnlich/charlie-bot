//! Take the control lock for operations that read the task-tree index.

use std::panic::Location;
use std::sync::atomic::Ordering;

use crate::{ControlGuard, Store, StoreResult};

/// The bound on index-warm retries while a caller queues for the control lock. Past it the
/// caller takes the plain lock: the index reads under the lock build the index or report its
/// state then, as they did before the warm existed.
const TREE_INDEX_WARM_RETRIES: usize = 3;

impl Store {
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
    self.control_lock_after_tree_index_as(false)
  }

  /// [`Store::control_lock_after_tree_index`], ahead of the queued ordinary callers when `for_user`, as
  /// [`Store::control_lock_for_user`] is.
  #[track_caller]
  pub(crate) fn control_lock_after_tree_index_as(
    &self,
    for_user: bool,
  ) -> StoreResult<impl Future<Output = StoreResult<ControlGuard>> + Send + '_> {
    Ok(self.queue_after_tree_index(Location::caller(), for_user))
  }

  /// [`Store::control_lock_after_tree_index`] through [`Store::lock_with_warm_state`], for a holder that reads the
  /// facts of `session_ids`.
  #[track_caller]
  pub fn control_lock_after_tree_index_with_facts<'a>(
    &'a self,
    session_ids: &'a [&'a str],
  ) -> impl Future<Output = StoreResult<ControlGuard>> + Send + 'a {
    let caller = Location::caller();
    self.lock_with_warm_state(session_ids, move || self.queue_after_tree_index(caller, false))
  }

  fn queue_after_tree_index(
    &self,
    caller: &'static Location<'static>,
    for_user: bool,
  ) -> impl Future<Output = StoreResult<ControlGuard>> + Send + '_ {
    let _ = self.tree_index();
    let first = self.control.queue(caller, for_user);
    async move {
      let mut guard = first.await;
      for _ in 0..TREE_INDEX_WARM_RETRIES {
        if self.tree_index_ready() {
          break;
        }
        guard.release().await?;
        let warm_failed = self.tree_index().is_err();
        guard = self.control.queue(caller, for_user).await;
        if warm_failed {
          break;
        }
      }
      Ok(guard)
    }
  }

  fn tree_index_ready(&self) -> bool {
    let slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    let Some(cached) = &slot.cached else { return false };
    let generation = self.task_tree_generation.load(Ordering::Acquire);
    // A retained snapshot applies its marks to a private copy without joining the flight.
    if cached.generation < generation {
      return self.self_handle.get().is_some();
    }
    !slot.has_pending_marks()
      && (self.self_handle.get().is_some()
        || cached.built_at.elapsed() < crate::task_tree::TREE_INDEX_TTL
        || crate::tree_index_hold::tree_index_age_held())
  }
}
