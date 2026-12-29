//! The order of the store's locks, with the listener-place and per-run locks that stand first in it.
//!
//! A holder takes **place → run → control → metadata**: never a lock that stands before one it holds. A place lock
//! serializes the operations on one listened chat place, and an operation on several places takes them all in one call,
//! in sorted order. The session that receives a
//! place has a lock of the same kind, taken in that call ([`crate::RECEIVING_SESSION`]). A run lock serializes
//! the writers of one run record, so a writer that needs no store-wide decision leaves the control lock alone. Every writer
//! of an existing record holds its run lock. A registration binds a new id to the lock reserved before control.
//!
//! [`LockOrder`] records what each task holds. A blocking take against the order fails a debug build, so a test run
//! finds it, and writes an error line in a release build.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::thread::{self, ThreadId};

use charliebot_core::logging::STORE_LOG_TARGET;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// The ranks of the four locks, first taken first.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub(crate) enum Rank {
  Place,
  Run,
  Control,
  Metadata,
}

/// The task that holds a lock, or the thread for code that no task runs.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Owner {
  Task(tokio::task::Id),
  Thread(ThreadId),
}

impl Owner {
  fn current() -> Self {
    tokio::task::try_id().map_or_else(|| Self::Thread(thread::current().id()), Self::Task)
  }
}

/// `(session_id, run_id)` of a run lock, or `(platform, place key)` of a place lock.
pub(crate) type RunKey = (String, String);

struct HeldLock {
  rank: Rank,
  run: Option<RunKey>,
}

/// The locks each owner holds.
#[derive(Default)]
pub(crate) struct LockOrder(StdMutex<HashMap<Owner, Vec<HeldLock>>>);

impl LockOrder {
  /// Report a take of a `rank` lock by a task that holds a lock standing after it.
  pub(crate) fn check(&self, rank: Rank) {
    let after = self.held().get(&Owner::current()).and_then(|locks| {
      // A second take of place locks could close a cycle with a task that holds them in the other order.
      locks
        .iter()
        .map(|lock| lock.rank)
        .find(|held| *held > rank || rank == Rank::Place && *held == rank)
    });
    let Some(held) = after else { return };
    tracing::error!(target: STORE_LOG_TARGET, taken = ?rank, held = ?held, "lock_order_violated");
    debug_assert!(false, "lock order violated: took the {rank:?} lock while holding {held:?}");
  }

  /// Report a wait for an fsync by a task that holds the control lock: every other writer would wait for the disk
  /// with it. A holder releases with [`crate::ControlGuard::release`], which waits once the lock is free.
  pub(crate) fn check_disk_wait(&self) {
    let under_control = self
      .held()
      .get(&Owner::current())
      .is_some_and(|locks| locks.iter().any(|lock| lock.rank == Rank::Control));
    if under_control {
      tracing::error!(target: STORE_LOG_TARGET, "disk_wait_under_control_lock");
      debug_assert!(false, "waited for an fsync while holding the control lock");
    }
  }

  /// Record that the current task holds a `rank` lock until the returned entry drops.
  pub(crate) fn hold(self: &Arc<Self>, rank: Rank) -> Held {
    self.enter(rank, None)
  }

  fn enter(self: &Arc<Self>, rank: Rank, run: Option<RunKey>) -> Held {
    let owner = Owner::current();
    self.held().entry(owner).or_default().push(HeldLock { rank, run: run.clone() });
    Held { order: Arc::clone(self), owner, rank, run }
  }

  pub(crate) fn holds_run(&self, key: &RunKey) -> bool {
    self
      .held()
      .get(&Owner::current())
      .is_some_and(|locks| locks.iter().any(|lock| lock.run.as_ref() == Some(key)))
  }

  fn held(&self) -> std::sync::MutexGuard<'_, HashMap<Owner, Vec<HeldLock>>> {
    self.0.lock().expect("lock order mutex is not poisoned")
  }
}

/// One held lock's entry in [`LockOrder`].
pub(crate) struct Held {
  order: Arc<LockOrder>,
  owner: Owner,
  rank: Rank,
  run: Option<RunKey>,
}

impl Drop for Held {
  fn drop(&mut self) {
    let mut held = self.order.held();
    let locks = held.get_mut(&self.owner).expect("a held lock has an entry");
    let at = locks
      .iter()
      .rposition(|lock| lock.rank == self.rank && lock.run == self.run)
      .expect("a held lock is listed");
    locks.remove(at);
    if locks.is_empty() {
      held.remove(&self.owner);
    }
  }
}

/// The run or place locks in use. An entry whose lock nobody holds or awaits is dead and is pruned.
#[derive(Default)]
pub(crate) struct KeyedLocks(StdMutex<HashMap<RunKey, Weak<Mutex<()>>>>);

impl KeyedLocks {
  pub(crate) fn lock_of(&self, key: &RunKey) -> Arc<Mutex<()>> {
    self.lock_or_insert(key, || Arc::new(Mutex::new(())))
  }

  /// Whether the lock of `key` has a user beyond its holder.
  #[cfg(any(test, feature = "write-faults"))]
  pub(crate) fn awaited(&self, key: &RunKey) -> bool {
    let locks = self.0.lock().expect("keyed lock map mutex is not poisoned");
    locks.get(key).is_some_and(|lock| lock.strong_count() > 1)
  }

  pub(crate) fn lock_or_insert(
    &self,
    key: &RunKey,
    create: impl FnOnce() -> Arc<Mutex<()>>,
  ) -> Arc<Mutex<()>> {
    let mut locks = self.0.lock().expect("keyed lock map mutex is not poisoned");
    if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
      return lock;
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = create();
    locks.insert(key.clone(), Arc::downgrade(&lock));
    lock
  }
}

/// Proof that the caller owns one run record's write lock.
pub struct RunGuard {
  _held: Held,
  _guard: OwnedMutexGuard<()>,
}

impl RunGuard {
  /// The proof for `guard`, the taken lock of the run that `key` names, recorded in `order`.
  pub(crate) fn new(order: &Arc<LockOrder>, key: RunKey, guard: OwnedMutexGuard<()>) -> Self {
    Self { _held: order.enter(Rank::Run, Some(key)), _guard: guard }
  }
}

/// Proof that the caller owns the locks of the listener places it named.
pub struct PlaceGuard {
  _locks: Vec<(Held, OwnedMutexGuard<()>)>,
}

impl PlaceGuard {
  /// The proof for `guards`, the taken locks of the places, recorded in `order`.
  pub(crate) fn new(order: &Arc<LockOrder>, guards: Vec<OwnedMutexGuard<()>>) -> Self {
    Self { _locks: guards.into_iter().map(|guard| (order.hold(Rank::Place), guard)).collect() }
  }
}

#[cfg(test)]
mod tests {
  use crate::store::test_support::make_test_store;
  use crate::{RunOutcome, RunOutcomeKind};

  #[tokio::test]
  #[should_panic(expected = "lock order violated: took the Run lock while holding Control")]
  async fn a_run_lock_taken_under_the_control_lock_fails() {
    let (_home, store) = make_test_store();
    let _control = store.control_lock().await;
    let _run = store.run_lock("synthetic", "run-a").await;
  }

  #[tokio::test]
  #[should_panic(expected = "lock order violated: took the Place lock while holding Control")]
  async fn a_place_lock_taken_under_the_control_lock_fails() {
    let (_home, store) = make_test_store();
    let _control = store.control_lock().await;
    let _place = store.place_locks([("slack", "T1-C2")]).await;
  }

  #[tokio::test]
  #[should_panic(expected = "lock order violated: took the Control lock while holding Metadata")]
  async fn the_control_lock_taken_under_a_metadata_lock_fails() {
    let (_home, store) = make_test_store();
    let _metadata = store.lock_for("synthetic").await;
    let _control = store.control_lock().await;
  }

  /// The finish reads the run's facts before the control lock. A stop request that lands in between decides the outcome.
  #[tokio::test]
  #[ignore = "integration"]
  async fn a_finish_takes_a_stop_that_landed_while_it_waited_for_the_control_lock() {
    let (_home, store) = make_test_store();
    let store = std::sync::Arc::new(store);
    let guard = store.control_lock().await;
    let run = serde_json::from_value(serde_json::json!({"id": "run-a", "session_id": "synthetic"}))
      .unwrap();
    store.register_run_locked(&guard, "synthetic", run, None).await.unwrap();
    let writer = tokio::spawn({
      let store = std::sync::Arc::clone(&store);
      async move { store.run_lock("synthetic", "run-a").await }
    });
    tokio::task::yield_now().await;
    assert!(!writer.is_finished(), "registration holds the new record through publication");
    guard.release().await.unwrap();
    drop(writer.await.unwrap());

    let guard = store.control_lock().await;
    let finish = tokio::spawn({
      let store = std::sync::Arc::clone(&store);
      async move {
        store.record_finish("synthetic", "run-a", RunOutcome::new(RunOutcomeKind::Success)).await
      }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!finish.is_finished(), "the finish waits for the control lock");
    store.append_stop_request_locked(&guard, "synthetic", "run-a", "synthetic-stop").await.unwrap();
    guard.release().await.unwrap();
    finish.await.unwrap().unwrap();
    assert_eq!(
      store.node_state("synthetic").unwrap().runs.terminal_outcome("run-a").unwrap(),
      Some(RunOutcomeKind::Interrupted)
    );
  }
}
