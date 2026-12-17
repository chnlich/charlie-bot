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

use charliebot_core::logging::STORE_LOG_TARGET;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::thread::Builder;
use std::time::Instant;

use crate::task_tree::{TREE_INDEX_TTL, build_tree_index_until};
use crate::task_tree_state::{CachedTreeIndex, TreeIndex};
use crate::tree_index_flight_state::LeaderGuard;
use crate::tree_index_hold::tree_index_age_held;
use crate::tree_index_rebuild_log::RebuildTimer;
use crate::{Store, StoreResult};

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
      // A snapshot the single-session marks dirtied is patched before it serves, so the read sees each mutation.
      if !self.patch_pending_tree_sessions(generation, should_stop)? {
        return Ok(None);
      }
      if self.task_tree_generation.load(Ordering::Acquire) != generation {
        continue;
      }
      let stale = {
        let slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
        if slot.has_pending_marks() && slot.cached.as_ref().is_some_and(|cached| cached.generation == generation) {
          continue;
        }
        match slot.cached.as_ref() {
          Some(cached) if cached.generation == generation => {
            if cached.built_at.elapsed() < TREE_INDEX_TTL || tree_index_age_held() {
              return Ok(Some(Arc::clone(&cached.index)));
            }
            Some(Arc::clone(&cached.index))
          }
          _ => None,
        }
      };
      // The cached snapshot agrees with the generation, so only its age is in question: past the TTL an external edit
      // may have landed. A store that holds its own handle refreshes off the reading thread and serves the snapshot. It
      // does so because the walk over a production-sized home outlasts the page request that finds it stale.
      if let Some(index) = stale
        && self.refresh_tree_index_in_background()
      {
        return Ok(Some(index));
      }
      if !self.tree_index_flight.shared_foreground {
        let built = self.publish_built_index(generation, should_stop)?;
        return self.merged_tree_index(generation, built, should_stop);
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

  /// Build the index as the flight's leader. The leader's guard is released after the publish, and the snapshot is then
  /// merged with the sessions that changed during the walk.
  fn lead_tree_index_build(
    &self,
    leader: LeaderGuard,
    generation: u64,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    #[cfg(test)]
    leader.run_test_hook()?;
    let built = self.publish_built_index(generation, should_stop)?;
    drop(leader);
    self.merged_tree_index(generation, built, should_stop)
  }

  /// The published snapshot with every pending mark merged in, or the built index when the cache moved on.
  fn merged_tree_index(
    &self,
    generation: u64,
    built: Option<Arc<TreeIndex>>,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    let Some(built) = built else {
      return Ok(None);
    };
    if !self.patch_pending_tree_sessions(generation, should_stop)? {
      return Ok(None);
    }
    if let Some(index) = self.cached_tree_index_at(generation) {
      return Ok(Some(index));
    }
    if self.task_tree_generation.load(Ordering::Acquire) != generation {
      return self.tree_index_until(should_stop);
    }
    Ok(Some(built))
  }

  /// Walk the home for the index and publish it, unless the tree generation moved while the walk ran.
  ///
  /// Dirty marks stay in the slot while the walk runs and are merged after publication. A build replaces only the
  /// snapshot it started from, so an older parallel build cannot overwrite a cache another build already published or
  /// patched.
  fn publish_built_index(
    &self,
    generation: u64,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    let expected = self.cached_tree_index_at(generation);
    self.walk_and_publish_index(generation, expected, should_stop)
  }

  fn walk_and_publish_index(
    &self,
    generation: u64,
    expected: Option<Arc<TreeIndex>>,
    should_stop: &mut impl FnMut() -> bool,
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    let timer = RebuildTimer::start(&self.tree_index_flight);
    let Some(built) = build_tree_index_until(self, should_stop)? else {
      return Ok(None);
    };
    #[cfg(test)]
    self.tree_index_flight.run_walk_hook()?;
    timer.finish(&self.tree_index_flight, built.index.metas.len());
    if should_stop() {
      return Ok(None);
    }
    let index = Arc::new(built.index);
    self.task_tree_index_builds.fetch_add(1, Ordering::Relaxed);
    let mut slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    let current = slot.cached.as_ref().filter(|cached| cached.generation == generation).map(|cached| &cached.index);
    let unchanged = match (expected.as_ref(), current) {
      (None, None) => true,
      (Some(expected), Some(current)) => Arc::ptr_eq(expected, current),
      _ => false,
    };
    if unchanged && self.task_tree_generation.load(Ordering::Acquire) == generation {
      slot.cached = Some(CachedTreeIndex {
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
  /// The refresh renews the index: the sessions whose inputs moved are merged into a copy that is published with the
  /// renewed age in one swap. It builds the index only when the renewal reports that the index must be built, or when
  /// the renewal fails; a failed renewal is logged first. A build that started is discarded when the tree generation
  /// moved while it ran, exactly as a foreground build's result is.
  fn refresh_tree_index_in_background(&self) -> bool {
    let Some(store) = self.tree_index_self.get().and_then(Weak::upgrade) else { return false };
    let Some(leader) = self.tree_index_flight.try_begin() else { return true };
    let generation = self.task_tree_generation.load(Ordering::Acquire);
    let spawned = Builder::new().name("task-tree-index-refresh".to_string()).spawn(move || {
      // The guard moves into the thread, so a spawn that fails drops it here and the flight clears as well.
      let _leader = leader;
      match store.renew_stale_tree_index(generation) {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => tracing::warn!(target: STORE_LOG_TARGET, %error, "tree_index_renewal_failed"),
      }
      if let Err(error) = store.publish_built_index(generation, &mut || false) {
        tracing::warn!(target: STORE_LOG_TARGET, %error, "tree_index_background_build_failed");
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

  use charliebot_core::test_support::LogCapture;

  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::{create_node, make_store};
  use crate::tree_index_flight_state::{USE_TREE_INDEX_SINGLE_FLIGHT, switch_on};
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

  /// Hold the leader's walk open: the walk reports `reached`, then waits until the test sets `released`. A rebuild's
  /// timer runs across the walk hook, so a caller that waits while the walk is held is counted in its line.
  fn hold_walk(store: &Store) -> Hold {
    let hold = Hold { reached: Arc::new(AtomicBool::new(false)), released: Arc::new(AtomicBool::new(false)) };
    let (reached, released) = (Arc::clone(&hold.reached), Arc::clone(&hold.released));
    store.tree_index_flight.set_walk_hook(move || {
      reached.store(true, Ordering::Release);
      wait_until("the test to release the walk", || released.load(Ordering::Acquire));
      Ok(())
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
  async fn a_rebuild_logs_the_callers_that_waited_on_its_walk() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "rebuild-log", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let hold = hold_walk(&store);
    let logs = LogCapture::default();
    let leader = {
      let (store, logs) = (Arc::clone(&store), logs.clone());
      std::thread::spawn(move || {
        let _capture = logs.install();
        store.task_tree_snapshot()
      })
    };
    wait_until("the leader to hold the walk", || hold.reached.load(Ordering::Acquire));
    let waiter = spawn_snapshot(&store);
    wait_until("the waiter to wait", || store.tree_index_flight.waiters() == 1);

    hold.released.store(true, Ordering::Release);
    join_within(leader).unwrap().unwrap();
    join_within(waiter).unwrap().unwrap();

    let text = logs.text();
    assert!(text.contains("task_tree_index_rebuilt"), "the rebuild logs its line: {text}");
    assert!(text.contains("waiters=1"), "the line counts the one caller that waited: {text}");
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
    assert!(store.task_tree_index.lock().unwrap().cached.is_none(), "the leader has not published yet");

    hold.released.store(true, Ordering::Release);
    assert!(join_within(leader).unwrap().is_ok(), "the leader finishes its build");
    assert!(store.task_tree_index.lock().unwrap().cached.is_some(), "the leader populates the cache");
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
    let enabled = switch_on(std::env::var_os(USE_TREE_INDEX_SINGLE_FLIGHT).as_deref());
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
