//! The state of the task-tree index's single-flight cold build: the flight's in-flight flag, its condition variable, the
//! switch that shares foreground builds, and the leader's guard that clears the flag on every exit.
//!
//! This module imports neither `store` nor `task_tree`, so the store can hold the flight without a module cycle. The
//! orchestration that runs on the store lives in `tree_index_flight`.
//!
//! Lock order: the flight's mutex is held only for the in-flight flag and the condition variable's wait. It is never held
//! across disk IO, and never nested with the index cache's mutex in either order.

use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(test)]
use crate::error::StoreResult;

/// The environment switch for the shared foreground build.
pub(crate) const USE_TREE_INDEX_SINGLE_FLIGHT: &str = "USE_TREE_INDEX_SINGLE_FLIGHT";

/// How long a waiter sleeps before it checks its stop request again.
const WAIT_SLICE: Duration = Duration::from_millis(50);

/// Whether the switch leaves the shared foreground build on: unset or invalid UTF-8 means on, and `0` or `false` (any
/// case) means off.
pub(crate) fn switch_on(value: Option<&OsStr>) -> bool {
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

/// A test hook a merge runs between taking its marks and applying them.
#[cfg(test)]
type MergeHook = Arc<dyn Fn() + Send + Sync>;

/// The store's coordinator for the index's cold build.
pub(crate) struct TreeIndexFlight {
  state: Mutex<IndexBuildFlight>,
  done: Condvar,
  /// Whether foreground misses share one build, as the switch set when the store opened.
  pub(crate) shared_foreground: bool,
  /// The callers that have waited for a build in flight since the store opened. A rebuild reads the change over its
  /// walk.
  waited: AtomicU64,
  #[cfg(test)]
  waiters: std::sync::atomic::AtomicUsize,
  /// Runs in the leader's build before it walks the home, so a test can hold the build open or make it fail.
  #[cfg(test)]
  leader_hook: Mutex<Option<LeaderHook>>,
  /// Runs after a cold build's walk and before its result is published, so a test can land a mark mid-build.
  #[cfg(test)]
  walk_hook: Mutex<Option<LeaderHook>>,
  /// Runs in a merge after it takes its marks and before it applies them, so a test can read the index mid-merge.
  #[cfg(test)]
  merge_hook: Mutex<Option<MergeHook>>,
}

/// The leader's claim on the build. Dropping it, on a return, an error or an unwind, clears the flight and wakes every
/// waiter.
pub(crate) struct LeaderGuard(Arc<TreeIndexFlight>);

impl Drop for LeaderGuard {
  fn drop(&mut self) {
    self.0.lock_state().in_flight = false;
    self.0.done.notify_all();
  }
}

impl LeaderGuard {
  /// Run the test hook that holds the build open or makes it fail.
  #[cfg(test)]
  pub(crate) fn run_test_hook(&self) -> StoreResult<()> {
    let hook = self.0.leader_hook.lock().expect("leader hook mutex is not poisoned").clone();
    hook.map_or(Ok(()), |hook| hook())
  }
}

impl TreeIndexFlight {
  pub(crate) fn new() -> Self {
    Self::with_shared_foreground(switch_on(
      std::env::var_os(USE_TREE_INDEX_SINGLE_FLIGHT).as_deref(),
    ))
  }

  #[cfg(test)]
  pub(crate) fn new_for_test(shared_foreground: bool) -> Self {
    Self::with_shared_foreground(shared_foreground)
  }

  fn with_shared_foreground(shared_foreground: bool) -> Self {
    Self {
      state: Mutex::new(IndexBuildFlight::default()),
      done: Condvar::new(),
      shared_foreground,
      waited: AtomicU64::new(0),
      #[cfg(test)]
      waiters: std::sync::atomic::AtomicUsize::new(0),
      #[cfg(test)]
      leader_hook: Mutex::new(None),
      #[cfg(test)]
      walk_hook: Mutex::new(None),
      #[cfg(test)]
      merge_hook: Mutex::new(None),
    }
  }

  /// The flight's state. The mutex guards one flag, so a poisoned lock still reads and clears it correctly. A leader's
  /// guard clears the flag during an unwind, and that must not panic again.
  fn lock_state(&self) -> MutexGuard<'_, IndexBuildFlight> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Lead a build, unless one is in flight.
  pub(crate) fn try_begin(self: &Arc<Self>) -> Option<LeaderGuard> {
    let mut state = self.lock_state();
    if state.in_flight {
      return None;
    }
    state.in_flight = true;
    Some(LeaderGuard(Arc::clone(self)))
  }

  /// Wait until no build is in flight, and report true. Report false as soon as `should_stop` holds, leaving the leader
  /// running.
  pub(crate) fn wait_idle(&self, should_stop: &mut impl FnMut() -> bool) -> bool {
    self.waited.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    self.waiters.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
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
    self.waiters.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    idle
  }

  /// The number of callers that have waited for a build in flight since the store opened.
  pub(crate) fn callers_waited(&self) -> u64 {
    self.waited.load(Ordering::Relaxed)
  }

  #[cfg(test)]
  pub(crate) fn set_leader_hook(&self, hook: impl Fn() -> StoreResult<()> + Send + Sync + 'static) {
    *self.leader_hook.lock().expect("leader hook mutex is not poisoned") = Some(Arc::new(hook));
  }

  /// Run the test hook that runs after the walk.
  #[cfg(test)]
  pub(crate) fn run_walk_hook(&self) -> StoreResult<()> {
    let hook = self.walk_hook.lock().expect("walk hook mutex is not poisoned").clone();
    hook.map_or(Ok(()), |hook| hook())
  }

  #[cfg(test)]
  pub(crate) fn set_walk_hook(&self, hook: impl Fn() -> StoreResult<()> + Send + Sync + 'static) {
    *self.walk_hook.lock().expect("walk hook mutex is not poisoned") = Some(Arc::new(hook));
  }

  /// Run the test hook that runs between a merge's take of its marks and its apply.
  #[cfg(test)]
  pub(crate) fn run_merge_hook(&self) {
    let hook = self.merge_hook.lock().expect("merge hook mutex is not poisoned").clone();
    if let Some(hook) = hook {
      hook();
    }
  }

  #[cfg(test)]
  pub(crate) fn set_merge_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
    *self.merge_hook.lock().expect("merge hook mutex is not poisoned") = Some(Arc::new(hook));
  }

  #[cfg(test)]
  pub(crate) fn in_flight(&self) -> bool {
    self.lock_state().in_flight
  }

  #[cfg(test)]
  pub(crate) fn waiters(&self) -> usize {
    self.waiters.load(std::sync::atomic::Ordering::Acquire)
  }
}
