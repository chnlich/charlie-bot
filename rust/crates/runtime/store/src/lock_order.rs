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
use std::panic::Location;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, Weak};

use charliebot_core::control_hold::{ControlHold, Owner, Position};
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

  /// Record that the current task holds a `rank` lock until the returned entry drops.
  #[track_caller]
  pub(crate) fn hold(self: &Arc<Self>, rank: Rank) -> Held {
    self.enter(rank, None, Location::caller())
  }

  /// [`LockOrder::hold`] of the control lock, which the disk-wait report names by the position that took it.
  pub(crate) fn hold_control(self: &Arc<Self>, taken_at: Position) -> Held {
    self.enter(Rank::Control, None, taken_at)
  }

  fn enter(self: &Arc<Self>, rank: Rank, run: Option<RunKey>, taken_at: Position) -> Held {
    let owner = Owner::current();
    self.held().entry(owner).or_default().push(HeldLock { rank, run: run.clone() });
    let control = (rank == Rank::Control).then(|| ControlHold::enter(taken_at));
    Held { order: Arc::clone(self), owner, rank, run, _control: control }
  }

  /// Whether the current task holds the control lock.
  pub(crate) fn holds_control(&self) -> bool {
    self
      .held()
      .get(&Owner::current())
      .is_some_and(|locks| locks.iter().any(|lock| lock.rank == Rank::Control))
  }

  pub(crate) fn holds_run(&self, key: &RunKey) -> bool {
    self
      .held()
      .get(&Owner::current())
      .is_some_and(|locks| locks.iter().any(|lock| lock.run.as_ref() == Some(key)))
  }

  fn held(&self) -> MutexGuard<'_, HashMap<Owner, Vec<HeldLock>>> {
    self.0.lock().expect("lock order mutex is not poisoned")
  }
}

/// One held lock's entry in [`LockOrder`].
pub(crate) struct Held {
  order: Arc<LockOrder>,
  owner: Owner,
  rank: Rank,
  run: Option<RunKey>,
  /// Set for the control lock, whose holders the shared file writers ask about.
  _control: Option<ControlHold>,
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
    Self { _held: order.enter(Rank::Run, Some(key), Location::caller()), _guard: guard }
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
  use std::fs;
  use std::io;
  use std::panic::{AssertUnwindSafe, catch_unwind};
  use std::path::Path;
  use std::sync::Arc;
  use std::time::Duration;

  use charliebot_core::fsutil::{self, StagedFile};
  use charliebot_core::off_worker::off_worker;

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
    let store = Arc::new(store);
    let guard = store.control_lock().await;
    let run = serde_json::from_value(serde_json::json!({"id": "run-a", "session_id": "synthetic"}))
      .unwrap();
    store.register_run_locked(&guard, "synthetic", run, None).await.unwrap();
    let writer = tokio::spawn({
      let store = Arc::clone(&store);
      async move { store.run_lock("synthetic", "run-a").await }
    });
    tokio::task::yield_now().await;
    assert!(!writer.is_finished(), "registration holds the new record through publication");
    guard.release().await.unwrap();
    drop(writer.await.unwrap());

    let guard = store.control_lock().await;
    let finish = tokio::spawn({
      let store = Arc::clone(&store);
      async move {
        store.record_finish("synthetic", "run-a", RunOutcome::new(RunOutcomeKind::Success)).await
      }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!finish.is_finished(), "the finish waits for the control lock");
    store.append_stop_request_locked(&guard, "synthetic", "run-a", "synthetic-stop").await.unwrap();
    guard.release().await.unwrap();
    finish.await.unwrap().unwrap();
    assert_eq!(
      store.node_state("synthetic").unwrap().runs.terminal_outcome("run-a").unwrap(),
      Some(RunOutcomeKind::Interrupted)
    );
  }

  /// One shared writer of a file that holds content when `existing` is set.
  struct Writer {
    name: &'static str,
    existing: bool,
    write: fn(&Path) -> io::Result<()>,
  }

  fn publish_staged(path: &Path) -> io::Result<()> {
    StagedFile::create(path)?.publish()
  }

  fn rename_over_without_exchange(path: &Path) -> io::Result<()> {
    /// Restores the exchange when the check's panic unwinds through the write.
    struct Restore;
    impl Drop for Restore {
      fn drop(&mut self) {
        fsutil::refuse_exchange(false);
      }
    }
    fsutil::refuse_exchange(true);
    let _restore = Restore;
    fsutil::atomic_write_text(path, "new")
  }

  /// The writers that wait for the disk: each syncs, or renames onto an existing file.
  const WAITING: &[Writer] = &[
    Writer { name: "staged publish", existing: true, write: publish_staged },
    Writer {
      name: "renamed",
      existing: true,
      write: |path| fsutil::atomic_write_text_renamed(path, "new"),
    },
    Writer {
      name: "stream",
      existing: true,
      write: |path| fsutil::atomic_write_stream(path, |_| Ok(())),
    },
    Writer {
      name: "build",
      existing: true,
      write: |path| fsutil::atomic_build_mode(path, 0o600, |_| Ok(())),
    },
    Writer { name: "no exchange", existing: true, write: rename_over_without_exchange },
    Writer {
      name: "synced",
      existing: false,
      write: |path| fsutil::atomic_write_text_synced(path, "new"),
    },
    Writer {
      name: "mode",
      existing: false,
      write: |path| fsutil::atomic_write_mode(path, b"new", 0o600),
    },
    Writer {
      name: "append",
      existing: false,
      write: |path| fsutil::append_line(path, b"new\n", 0o600).map(drop),
    },
    Writer { name: "sync data", existing: true, write: fsutil::sync_data },
    Writer { name: "truncate", existing: true, write: |path| fsutil::truncate_locked(path, 0) },
  ];

  /// The writers that do not wait: an exchange, a rename to a new path and an unsynced append.
  const FREE: &[Writer] = &[
    Writer {
      name: "exchange",
      existing: true,
      write: |path| fsutil::atomic_write_text(path, "new"),
    },
    Writer { name: "new staged publish", existing: false, write: publish_staged },
    Writer {
      name: "exchanged stream",
      existing: true,
      write: |path| fsutil::atomic_write_stream_exchanged(path, |_| Ok(())),
    },
    Writer {
      name: "new exchange writer",
      existing: false,
      write: |path| fsutil::atomic_write_text(path, "new"),
    },
    Writer {
      name: "new renamed",
      existing: false,
      write: |path| fsutil::atomic_write_text_renamed(path, "new"),
    },
    Writer {
      name: "new stream",
      existing: false,
      write: |path| fsutil::atomic_write_stream(path, |_| Ok(())),
    },
    Writer {
      name: "new build",
      existing: false,
      write: |path| fsutil::atomic_build_mode(path, 0o600, |_| Ok(())),
    },
    Writer {
      name: "unsynced append",
      existing: true,
      write: |path| fsutil::append_line_unsynced(path, b"new\n", 0o600).map(drop),
    },
  ];

  /// Run `writer` on a fresh file, and return whether the check failed it.
  fn fails(writer: &Writer) -> bool {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("record");
    if writer.existing {
      fs::write(&path, "old").unwrap();
    }
    match catch_unwind(AssertUnwindSafe(|| (writer.write)(&path))) {
      Ok(written) => {
        written.unwrap_or_else(|error| panic!("{}: {error}", writer.name));
        false
      }
      Err(panic) => {
        let message = panic.downcast_ref::<String>().expect("an assertion message");
        assert!(message.contains("holding the control lock"), "{}: {message}", writer.name);
        true
      }
    }
  }

  #[tokio::test]
  async fn a_disk_wait_report_names_the_position_that_took_the_lock_and_the_one_that_waits() {
    let (home, store) = make_test_store();
    let path = home.path().join("record");
    let (_guard, taken) = (store.control_lock().await, line!());
    let waits = line!() + 1;
    let report = catch_unwind(|| fsutil::atomic_write_text_synced(&path, "new")).unwrap_err();
    let report = report.downcast_ref::<String>().expect("an assertion message");
    for (role, line) in [("taken", taken), ("waiting", waits)] {
      let position = format!("{role} at {}:{line}:", file!());
      assert!(report.contains(&position), "{position} in {report}");
    }
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn only_a_writer_that_waits_for_the_disk_fails_under_the_control_lock() {
    let (_home, store) = make_test_store();
    let check = |held: bool| {
      for writer in WAITING {
        assert_eq!(fails(writer), held, "{}, held: {held}", writer.name);
        assert_eq!(off_worker(|| fails(writer)), held, "{} off worker, held: {held}", writer.name);
      }
      for writer in FREE {
        assert!(!fails(writer), "{}, held: {held}", writer.name);
      }
    };
    check(false);
    let guard = store.control_lock().await;
    check(true);
    guard.release().await.unwrap();
    check(false);
  }
}
