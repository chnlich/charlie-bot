//! The single-flight coordinator of the task-tree index's cold build.
//!
//! One build of the index runs at a time, whichever path starts it. A foreground read that misses the cache leads the
//! build or waits for its leader, then reads the cache again. A background refresh leads its build only when none is in
//! flight, and otherwise leaves the stale snapshot in place. The leader's [`LeaderGuard`] clears the flight on every
//! exit, so a failed or unwound build wakes its waiters, and one of them leads the next build.
//!
//! Lock order: the flight's mutex is held only for the in-flight flag and the condition variable's wait. It is never held
//! across disk IO, and never nested with the index cache's mutex in either order.
//!
//! The switch `USE_TREE_INDEX_SINGLE_FLIGHT` turns the foreground sharing off. Each foreground miss then builds on its
//! own, as before the flight. The background refresh keeps its one-build flight in both states.

use std::ffi::OsStr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::task_tree::{TREE_INDEX_TTL, build_tree_index_until};
use crate::task_tree_state::{CachedTreeIndex, TreeIndex};
use crate::{Store, StoreResult};

/// The environment switch for the shared foreground build.
pub(crate) const USE_TREE_INDEX_SINGLE_FLIGHT: &str = "USE_TREE_INDEX_SINGLE_FLIGHT";

/// How long a waiter sleeps before it checks its stop request again.
const WAIT_SLICE: Duration = Duration::from_millis(50);

/// Whether the switch leaves the shared foreground build on: unset or invalid UTF-8 means on, and `0` or `false` (any
/// case) means off.
fn switch_on(value: Option<&OsStr>) -> bool {
  match value.and_then(OsStr::to_str) {
    Some(value) => {
      let value = value.trim();
      value != "0" && !value.eq_ignore_ascii_case("false")
    }
    None => true,
  }
}

/// The flight's shared state: whether a build is in flight. Its mutex guards this flag alone.
#[derive(Default)]
struct IndexBuildFlight {
  in_flight: bool,
}

/// A test hook the leader runs before its walk.
#[cfg(test)]
type LeaderHook = Arc<dyn Fn() -> StoreResult<()> + Send + Sync>;

/// The store's coordinator for the index's cold build.
pub(crate) struct TreeIndexFlight {
  state: Mutex<IndexBuildFlight>,
  done: Condvar,
  /// Whether foreground misses share one build, as the switch set when the store opened.
  shared_foreground: bool,
  #[cfg(test)]
  waiters: std::sync::atomic::AtomicUsize,
  /// Runs in the leader's build before it walks the home, so a test can hold the build open or make it fail.
  #[cfg(test)]
  leader_hook: Mutex<Option<LeaderHook>>,
}

/// The leader's claim on the build. Dropping it, on a return, an error or an unwind, clears the flight and wakes every
/// waiter.
struct LeaderGuard(Arc<TreeIndexFlight>);

impl Drop for LeaderGuard {
  fn drop(&mut self) {
    self.0.lock_state().in_flight = false;
    self.0.done.notify_all();
  }
}

impl LeaderGuard {
  /// Run the test hook that holds the build open or makes it fail.
  #[cfg(test)]
  fn run_test_hook(&self) -> StoreResult<()> {
    let hook = self.0.leader_hook.lock().expect("leader hook mutex is not poisoned").clone();
    hook.map_or(Ok(()), |hook| hook())
  }
}

impl TreeIndexFlight {
  pub(crate) fn new() -> Self {
    Self {
      state: Mutex::new(IndexBuildFlight::default()),
      done: Condvar::new(),
      shared_foreground: switch_on(std::env::var_os(USE_TREE_INDEX_SINGLE_FLIGHT).as_deref()),
      #[cfg(test)]
      waiters: std::sync::atomic::AtomicUsize::new(0),
      #[cfg(test)]
      leader_hook: Mutex::new(None),
    }
  }

  /// The flight's state. The mutex guards one flag, so a poisoned lock still reads and clears it correctly. A leader's
  /// guard clears the flag during an unwind, and that must not panic again.
  fn lock_state(&self) -> MutexGuard<'_, IndexBuildFlight> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Lead a build, unless one is in flight.
  fn try_begin(self: &Arc<Self>) -> Option<LeaderGuard> {
    let mut state = self.lock_state();
    if state.in_flight {
      return None;
    }
    state.in_flight = true;
    Some(LeaderGuard(Arc::clone(self)))
  }

  /// Wait until no build is in flight, and report true. Report false as soon as `should_stop` holds, leaving the leader
  /// running.
  fn wait_idle(&self, should_stop: &mut impl FnMut() -> bool) -> bool {
    #[cfg(test)]
    self.waiters.fetch_add(1, Ordering::AcqRel);
    let idle = loop {
      if should_stop() {
        break false;
      }
      let state = self.lock_state();
      if !state.in_flight {
        break true;
      }
      let _ = self.done.wait_timeout(state, WAIT_SLICE).unwrap_or_else(PoisonError::into_inner);
    };
    #[cfg(test)]
    self.waiters.fetch_sub(1, Ordering::AcqRel);
    idle
  }

  #[cfg(test)]
  pub(crate) fn set_leader_hook(&self, hook: impl Fn() -> StoreResult<()> + Send + Sync + 'static) {
    *self.leader_hook.lock().expect("leader hook mutex is not poisoned") = Some(Arc::new(hook));
  }

  #[cfg(test)]
  pub(crate) fn in_flight(&self) -> bool {
    self.lock_state().in_flight
  }

  #[cfg(test)]
  pub(crate) fn waiters(&self) -> usize {
    self.waiters.load(Ordering::Acquire)
  }
}

impl Store {
  /// The task-tree index at the current generation.
  ///
  /// A fresh snapshot serves at once. A stale one serves while a background refresh rebuilds it. A miss is built by one
  /// leader, and every other miss waits for it and then reads the cache again.
  pub(crate) fn tree_index_until(&self, should_stop: &mut impl FnMut() -> bool) -> StoreResult<Option<Arc<TreeIndex>>> {
    loop {
      if should_stop() {
        return Ok(None);
      }
      let generation = self.task_tree_generation.load(Ordering::Acquire);
      let stale = {
        let cached = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
        match cached.as_ref() {
          Some(cached) if cached.generation == generation => {
            if cached.built_at.elapsed() < TREE_INDEX_TTL {
              return Ok(Some(Arc::clone(&cached.index)));
            }
            Some(Arc::clone(&cached.index))
          }
          _ => None,
        }
      };
      // The cached snapshot agrees with the generation, so only its age is in question: past the TTL an external edit
      // may have landed. A store that holds its own handle rebuilds off the reading thread and serves the snapshot. It
      // does so because the walk over a production-sized home outlasts the page request that finds it stale.
      if let Some(index) = stale
        && self.refresh_tree_index_in_background()
      {
        return Ok(Some(index));
      }
      if !self.tree_index_flight.shared_foreground {
        return self.publish_built_index(generation, should_stop);
      }
      match self.tree_index_flight.try_begin() {
        Some(leader) => return self.lead_tree_index_build(leader, generation, should_stop),
        None => {
          if !self.tree_index_flight.wait_idle(should_stop) {
            return Ok(None);
          }
        }
      }
    }
  }

  /// Build the index as the flight's leader. The leader's guard outlives the publish, so the waiters read the snapshot
  /// once the flight clears.
  fn lead_tree_index_build(
    &self,
    _leader: LeaderGuard,
    generation: u64,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    #[cfg(test)]
    _leader.run_test_hook()?;
    self.publish_built_index(generation, should_stop)
  }

  /// Walk the home for the index and publish it, unless the tree generation moved while the walk ran.
  fn publish_built_index(
    &self,
    generation: u64,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    let Some(built) = build_tree_index_until(self, should_stop)? else {
      return Ok(None);
    };
    if should_stop() {
      return Ok(None);
    }
    let index = Arc::new(built.index);
    self.task_tree_index_builds.fetch_add(1, Ordering::Relaxed);
    if self.task_tree_generation.load(Ordering::Acquire) == generation {
      *self.task_tree_index.lock().expect("task tree index mutex is not poisoned") = Some(CachedTreeIndex {
        generation,
        built_at: Instant::now(),
        index: Arc::clone(&index),
        sessions_dir: built.sessions_dir,
        sweep_cursor: 0,
      });
    }
    Ok(Some(index))
  }

  /// Start one background refresh of a stale index, or report that one is in flight, or that the store has no handle to
  /// refresh itself through.
  ///
  /// The refresh renews the index when the home still holds the inputs it read. Otherwise it rebuilds the index. A
  /// build that started is discarded when the tree generation moved while it ran, exactly as a foreground build's
  /// result is.
  fn refresh_tree_index_in_background(&self) -> bool {
    let Some(store) = self.tree_index_self.get().and_then(Weak::upgrade) else { return false };
    let Some(leader) = self.tree_index_flight.try_begin() else { return true };
    let generation = self.task_tree_generation.load(Ordering::Acquire);
    let spawned = std::thread::Builder::new().name("task-tree-index-refresh".to_string()).spawn(move || {
      // The guard moves into the thread, so a spawn that fails drops it here and the flight clears as well.
      let _leader = leader;
      if store.renew_stale_tree_index(generation) {
        return;
      }
      if let Err(error) = store.publish_built_index(generation, &mut || false) {
        tracing::warn!(target: "charliebot_store", %error, "tree_index_background_build_failed");
      }
    });
    spawned.is_ok()
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicBool, Ordering};
  use std::sync::{Arc, Mutex};
  use std::thread::JoinHandle;
  use std::time::{Duration, Instant};

  use super::switch_on;
  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::{create_node, make_store};
  use crate::{Store, StoreError, StoreResult};

  /// The longest a test waits for another thread to reach a point.
  const PATIENCE: Duration = Duration::from_secs(10);

  fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
      assert!(Instant::now() < deadline, "timed out waiting for {what}");
      std::thread::sleep(Duration::from_millis(1));
    }
  }

  /// Join a thread, failing rather than hanging when it has not finished.
  fn join_within<T>(handle: JoinHandle<T>) -> std::thread::Result<T> {
    wait_until("the thread to finish", || handle.is_finished());
    handle.join()
  }

  /// The leader hold of one test: the leader reports `reached`, then its build waits until the test sets `released`.
  struct Hold {
    reached: Arc<AtomicBool>,
    released: Arc<AtomicBool>,
  }

  /// Hold the next leader's build open. The first leader run then calls `first` after release; later runs succeed.
  fn hold_leader(store: &Store, first: impl FnOnce() -> StoreResult<()> + Send + 'static) -> Hold {
    let hold = Hold { reached: Arc::new(AtomicBool::new(false)), released: Arc::new(AtomicBool::new(false)) };
    let (reached, released) = (Arc::clone(&hold.reached), Arc::clone(&hold.released));
    let first = Mutex::new(Some(first));
    store.tree_index_flight.set_leader_hook(move || {
      let Some(first) = first.lock().expect("hook mutex is not poisoned").take() else { return Ok(()) };
      reached.store(true, Ordering::Release);
      wait_until("the test to release the leader", || released.load(Ordering::Acquire));
      first()
    });
    hold
  }

  fn spawn_snapshot(store: &Arc<Store>) -> JoinHandle<StoreResult<crate::task_tree::TaskTreeSnapshot>> {
    let store = Arc::clone(store);
    std::thread::spawn(move || store.task_tree_snapshot())
  }

  #[tokio::test]
  async fn the_shared_build_runs_once_for_foreground_misses_and_a_background_refresh() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "flight-root", None, TaskProfile::Manager).await;
    store.enable_tree_index_background_refresh();
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    let hold = hold_leader(&store, || Ok(()));

    let leader = spawn_snapshot(&store);
    wait_until("the leader to hold the build", || hold.reached.load(Ordering::Acquire));
    let waiters: Vec<_> = (0..3).map(|_| spawn_snapshot(&store)).collect();
    wait_until("the foreground misses to wait", || store.tree_index_flight.waiters() == 3);

    assert!(store.refresh_tree_index_in_background(), "a refresh during the build reports it in flight");
    assert!(store.tree_index_flight.in_flight(), "the refresh leaves the leader's build alone");
    hold.released.store(true, Ordering::Release);

    let snapshot = join_within(leader).unwrap().unwrap();
    for waiter in waiters {
      let waited = join_within(waiter).unwrap().unwrap();
      assert!(Arc::ptr_eq(&snapshot.index, &waited.index), "every foreground caller receives the built snapshot");
    }
    assert_eq!(store.task_tree_index_build_count(), builds_before + 1, "exactly one walk ran for the cold build");
    assert!(!store.tree_index_flight.in_flight());
  }

  #[tokio::test]
  async fn a_waiter_whose_stop_request_holds_returns_without_interrupting_the_leader() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "flight-cancel", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let hold = hold_leader(&store, || Ok(()));

    let leader = spawn_snapshot(&store);
    wait_until("the leader to hold the build", || hold.reached.load(Ordering::Acquire));
    let stop = Arc::new(AtomicBool::new(false));
    let waiter = {
      let (store, stop) = (Arc::clone(&store), Arc::clone(&stop));
      std::thread::spawn(move || store.tree_index_until(&mut || stop.load(Ordering::Acquire)))
    };
    wait_until("the waiter to wait", || store.tree_index_flight.waiters() == 1);

    let requested = Instant::now();
    stop.store(true, Ordering::Release);
    assert!(join_within(waiter).unwrap().unwrap().is_none(), "a stopped waiter returns no index");
    assert!(requested.elapsed() < Duration::from_secs(1), "the stopped waiter returns promptly");
    assert!(store.tree_index_flight.in_flight(), "the leader keeps its build");
    assert!(store.task_tree_index.lock().unwrap().is_none(), "the leader has not published yet");

    hold.released.store(true, Ordering::Release);
    assert!(join_within(leader).unwrap().is_ok(), "the leader finishes its build");
    assert!(store.task_tree_index.lock().unwrap().is_some(), "the leader populates the cache");
    assert_eq!(store.task_tree_index_build_count(), 1);
  }

  #[tokio::test]
  async fn a_leader_that_fails_clears_the_flight_and_a_waiter_leads_the_next_build() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "flight-error", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    let hold = hold_leader(&store, || Err(StoreError::new("injected leader failure")));

    let leader = spawn_snapshot(&store);
    wait_until("the leader to hold the build", || hold.reached.load(Ordering::Acquire));
    let waiter = spawn_snapshot(&store);
    wait_until("the waiter to wait", || store.tree_index_flight.waiters() == 1);

    hold.released.store(true, Ordering::Release);
    assert!(join_within(leader).unwrap().is_err(), "the leader reports its failure to its own caller");
    assert!(join_within(waiter).unwrap().is_ok(), "the waiter builds after the failed leader");
    assert_eq!(store.task_tree_index_build_count(), builds_before + 1);
    assert!(!store.tree_index_flight.in_flight());
  }

  #[tokio::test]
  async fn a_leader_that_panics_wakes_its_waiters_without_deadlock() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "flight-panic", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    let hold = hold_leader(&store, || panic!("injected leader panic"));

    let leader = spawn_snapshot(&store);
    wait_until("the leader to hold the build", || hold.reached.load(Ordering::Acquire));
    let waiter = spawn_snapshot(&store);
    wait_until("the waiter to wait", || store.tree_index_flight.waiters() == 1);

    hold.released.store(true, Ordering::Release);
    assert!(join_within(leader).is_err(), "the leader unwinds");
    assert!(join_within(waiter).unwrap().is_ok(), "the waiter builds after the unwound leader");
    assert_eq!(store.task_tree_index_build_count(), builds_before + 1);
    assert!(!store.tree_index_flight.in_flight());
  }

  #[tokio::test]
  async fn a_cold_snapshot_uses_the_configured_single_flight_path() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    create_node(&store, "flight-switch", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let enabled = switch_on(std::env::var_os(super::USE_TREE_INDEX_SINGLE_FLIGHT).as_deref());
    store.tree_index_flight.set_leader_hook(|| Err(StoreError::new("the enabled flight reaches its leader hook")));

    let snapshot = store.task_tree_snapshot();
    if enabled {
      assert!(snapshot.is_err(), "the enabled path enters the shared flight");
    } else {
      assert!(snapshot.is_ok(), "the disabled path builds directly");
    }
    assert!(!store.tree_index_flight.in_flight());
  }

  #[test]
  fn the_flight_switch_is_on_unless_it_reads_zero_or_false() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    assert!(switch_on(None));
    assert!(switch_on(Some(OsStr::new("1"))));
    assert!(switch_on(Some(OsStr::from_bytes(&[0xff]))), "invalid UTF-8 leaves the switch on");
    assert!(!switch_on(Some(OsStr::new("0"))));
    assert!(!switch_on(Some(OsStr::new("false"))));
    assert!(!switch_on(Some(OsStr::new("FALSE"))));
  }
}
