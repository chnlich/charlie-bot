//! The single-flight coordinator of the task-tree index's cold build.
//!
//! One build of the index runs at a time, whichever path starts it. A foreground read that misses the cache leads the
//! build or waits for its leader, then reads the cache again. A background refresh leads its build only when none is in
//! flight, and otherwise leaves the stale snapshot in place. A generation miss with a retained snapshot serves that
//! snapshot patched with the sessions marked since it, and starts the one background build without waiting for it.
//! Only a first build, with no snapshot to serve, makes a reader wait. The leader's [`LeaderGuard`] clears the flight
//! on every exit, so a failed or unwound build wakes its waiters, and one of them leads the next build.
//!
//! Lock order: the flight's mutex is held only for the in-flight flag and the condition variable's wait. It is never held
//! across disk IO, and never nested with the index cache's mutex in either order.
//!
//! The switch `USE_TREE_INDEX_SINGLE_FLIGHT` turns the foreground sharing off. Each foreground miss then builds on its
//! own, as before the flight. The background refresh keeps its one-build flight in both states.

use charliebot_core::io_ledger;
use charliebot_core::logging::STORE_LOG_TARGET;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::thread::Builder;
use std::time::Instant;

use crate::task_tree::{TREE_INDEX_TTL, build_tree_index_until};
use crate::task_tree_state::{CachedTreeIndex, TreeIndex, TreeIndexSlot};
use crate::tree_index_flight_state::LeaderGuard;
use crate::tree_index_hold::tree_index_age_held;
use crate::tree_index_rebuild_log::RebuildTimer;
use crate::{Store, StoreResult};

impl Store {
  /// The task-tree index at the current generation.
  ///
  /// A fresh snapshot serves at once. A stale one serves while a background refresh rebuilds it. A snapshot kept by a
  /// generation bump serves patched with the marks while the background build runs. With no snapshot, a miss is
  /// built by one leader, and every other miss waits for it and then reads the cache again.
  pub(crate) fn tree_index_until(
    &self,
    should_stop: &mut (impl FnMut() -> bool + Send),
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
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
      let (stale, retained) = {
        let slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
        if slot.has_pending_marks()
          && slot.cached.as_ref().is_some_and(|cached| cached.generation == generation)
        {
          continue;
        }
        match slot.cached.as_ref() {
          Some(cached) if cached.generation == generation => {
            if cached.built_at.elapsed() < TREE_INDEX_TTL || tree_index_age_held() {
              return Ok(Some(Arc::clone(&cached.index)));
            }
            (Some(Arc::clone(&cached.index)), None)
          }
          // A generation bump kept this snapshot, so it serves patched with the sessions marked since it.
          Some(cached) if cached.generation < generation => {
            (None, Some((Arc::clone(&cached.index), owed_tree_marks(&slot))))
          }
          _ => (None, None),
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
      if let Some((snapshot, marks)) = retained
        && let Some(index) = self.serve_retained_tree_index(&snapshot, &marks)?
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
    should_stop: &mut (impl FnMut() -> bool + Send),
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
    should_stop: &mut (impl FnMut() -> bool + Send),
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
    should_stop: &mut (impl FnMut() -> bool + Send),
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    let expected = self.cached_tree_index_at(generation);
    self.walk_and_publish_index(generation, expected, should_stop)
  }

  fn walk_and_publish_index(
    &self,
    generation: u64,
    expected: Option<Arc<TreeIndex>>,
    should_stop: &mut (impl FnMut() -> bool + Send),
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    let cause = self.tree_rebuild_cause();
    let timer = RebuildTimer::start(&self.tree_index_flight);
    let Some(built) =
      io_ledger::measured("tree_index_build", || build_tree_index_until(self, should_stop))?
    else {
      return Ok(None);
    };
    #[cfg(test)]
    self.tree_index_flight.run_walk_hook()?;
    timer.finish(&self.tree_index_flight, cause, built.index.metas.len(), &built.times);
    if should_stop() {
      return Ok(None);
    }
    let index = Arc::new(built.index);
    self.task_tree_index_builds.fetch_add(1, Ordering::Relaxed);
    let mut slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    let current = slot
      .cached
      .as_ref()
      .filter(|cached| cached.generation == generation)
      .map(|cached| &cached.index);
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
      slot.rebuild_cause = None;
    }
    Ok(Some(index))
  }

  /// Why the walk that starts now is a full build.
  fn tree_rebuild_cause(&self) -> &'static str {
    let slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    match (slot.rebuild_cause, &slot.cached) {
      (Some(cause), _) => cause,
      (None, None) => "no_snapshot",
      (None, Some(_)) => "renewal_declined",
    }
  }

  /// Start one background refresh of a stale index, or report that one is in flight, or that the store has no handle to
  /// refresh itself through.
  ///
  /// The refresh renews the index: the sessions whose inputs moved are merged into a copy that is published with the
  /// renewed age in one swap. It builds the index only when the renewal reports that the index must be built, or when
  /// the renewal fails; a failed renewal is logged first. A build that started is discarded when the tree generation
  /// moved while it ran, exactly as a foreground build's result is.
  fn refresh_tree_index_in_background(&self) -> bool {
    let Some(store) = self.self_handle.get().and_then(Weak::upgrade) else { return false };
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

  /// Serve a snapshot that a generation bump kept, patched with the sessions marked since it, while one background
  /// build replaces it. A refresh that finds a build in flight leaves that build alone, so one build runs per
  /// generation.
  ///
  /// None when the marks cannot apply in place, or when no background build can start (a store without its handle).
  /// The caller then takes the foreground path, which builds or waits for the flight.
  fn serve_retained_tree_index(
    &self,
    snapshot: &Arc<TreeIndex>,
    marks: &HashSet<String>,
  ) -> StoreResult<Option<Arc<TreeIndex>>> {
    let patched = if marks.is_empty() {
      Arc::clone(snapshot)
    } else {
      let Some(copy) = self.merged_copy_of_sessions(snapshot, marks)? else {
        return Ok(None);
      };
      Arc::new(copy)
    };
    if !self.refresh_tree_index_in_background() {
      return Ok(None);
    }
    Ok(Some(patched))
  }
}

/// The sessions a cached index still owes a merge: the marks not yet taken, and the marks a merge holds.
fn owed_tree_marks(slot: &TreeIndexSlot) -> HashSet<String> {
  slot.dirty_tree_sessions.union(&slot.merging_tree_sessions).cloned().collect()
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;
  use std::path::Path;
  use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
  use std::sync::{Arc, Mutex};
  use std::thread::JoinHandle;
  use std::time::{Duration, Instant};

  use charliebot_core::env_switch;
  use charliebot_core::test_support::LogCapture;

  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::{create_node, make_store};
  use crate::task_tree_state::TreeIndex;
  use crate::tree_index_flight_state::USE_TREE_INDEX_SINGLE_FLIGHT;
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
    let hold = Hold {
      reached: Arc::new(AtomicBool::new(false)),
      released: Arc::new(AtomicBool::new(false)),
    };
    let (reached, released) = (Arc::clone(&hold.reached), Arc::clone(&hold.released));
    let first = Mutex::new(Some(first));
    store.tree_index_flight.set_leader_hook(move || {
      let Some(first) = first.lock().expect("hook mutex is not poisoned").take() else {
        return Ok(());
      };
      reached.store(true, Ordering::Release);
      wait_until("the test to release the leader", || released.load(Ordering::Acquire));
      first()
    });
    hold
  }

  /// Hold the leader's walk open: the walk reports `reached`, then waits until the test sets `released`. A rebuild's
  /// timer runs across the walk hook, so a caller that waits while the walk is held is counted in its line.
  fn hold_walk(store: &Store) -> Hold {
    let hold = Hold {
      reached: Arc::new(AtomicBool::new(false)),
      released: Arc::new(AtomicBool::new(false)),
    };
    let (reached, released) = (Arc::clone(&hold.reached), Arc::clone(&hold.released));
    store.tree_index_flight.set_walk_hook(move || {
      reached.store(true, Ordering::Release);
      wait_until("the test to release the walk", || released.load(Ordering::Acquire));
      Ok(())
    });
    hold
  }

  fn spawn_snapshot(
    store: &Arc<Store>,
  ) -> JoinHandle<StoreResult<crate::task_tree::TaskTreeSnapshot>> {
    let store = Arc::clone(store);
    std::thread::spawn(move || store.task_tree_snapshot())
  }

  #[tokio::test]
  async fn the_shared_build_runs_once_for_foreground_misses_and_a_background_refresh() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "flight-root", None, TaskProfile::Manager).await;
    store.enable_background_refresh();
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    let hold = hold_leader(&store, || Ok(()));

    let leader = spawn_snapshot(&store);
    wait_until("the leader to hold the build", || hold.reached.load(Ordering::Acquire));
    let waiters: Vec<_> = (0..3).map(|_| spawn_snapshot(&store)).collect();
    wait_until("the foreground misses to wait", || store.tree_index_flight.waiters() == 3);

    assert!(
      store.refresh_tree_index_in_background(),
      "a refresh during the build reports it in flight"
    );
    assert!(store.tree_index_flight.in_flight(), "the refresh leaves the leader's build alone");
    hold.released.store(true, Ordering::Release);

    let snapshot = join_within(leader).unwrap().unwrap();
    for waiter in waiters {
      let waited = join_within(waiter).unwrap().unwrap();
      assert!(
        Arc::ptr_eq(&snapshot.index, &waited.index),
        "every foreground caller receives the built snapshot"
      );
    }
    assert_eq!(
      store.task_tree_index_build_count(),
      builds_before + 1,
      "exactly one walk ran for the cold build"
    );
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
    assert!(
      text.contains("cause=\"invalidate_requested\""),
      "the line names the invalidation: {text}"
    );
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
    assert!(
      store.task_tree_index.lock().unwrap().cached.is_none(),
      "the leader has not published yet"
    );

    hold.released.store(true, Ordering::Release);
    assert!(join_within(leader).unwrap().is_ok(), "the leader finishes its build");
    assert!(
      store.task_tree_index.lock().unwrap().cached.is_some(),
      "the leader populates the cache"
    );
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
    assert!(
      join_within(leader).unwrap().is_err(),
      "the leader reports its failure to its own caller"
    );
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
    let enabled = env_switch::on_unless_off(USE_TREE_INDEX_SINGLE_FLIGHT);
    store
      .tree_index_flight
      .set_leader_hook(|| Err(StoreError::new("the enabled flight reaches its leader hook")));

    let snapshot = store.task_tree_snapshot();
    if enabled {
      assert!(snapshot.is_err(), "the enabled path enters the shared flight");
    } else {
      assert!(snapshot.is_ok(), "the disabled path builds directly");
    }
    assert!(!store.tree_index_flight.in_flight());
  }

  /// The session ids a snapshot lists.
  fn listed_ids(index: &TreeIndex) -> HashSet<String> {
    index.inputs.iter().map(|input| input.session_id.to_string()).collect()
  }

  /// A store with the incremental patch on, so a generation bump keeps its snapshot and marks.
  fn incremental_store(home: &Path) -> Store {
    let mut store = make_store(home);
    store.incremental_tree_index = true;
    store
  }

  /// Hold every walk open and count the walks that start. Each walk reports its start, then waits until `released`.
  fn hold_walks_counted(store: &Store) -> (Arc<AtomicUsize>, Arc<AtomicBool>) {
    let walks = Arc::new(AtomicUsize::new(0));
    let released = Arc::new(AtomicBool::new(false));
    let (count, gate) = (Arc::clone(&walks), Arc::clone(&released));
    store.tree_index_flight.set_walk_hook(move || {
      count.fetch_add(1, Ordering::AcqRel);
      wait_until("the test to release the walk", || gate.load(Ordering::Acquire));
      Ok(())
    });
    (walks, released)
  }

  /// One read as the `/api/sessions/` route runs it: on a blocking thread, within two seconds.
  async fn read_within(store: &Arc<Store>) -> Arc<TreeIndex> {
    let reader = Arc::clone(store);
    let read = tokio::task::spawn_blocking(move || reader.tree_index());
    tokio::time::timeout(Duration::from_secs(2), read)
      .await
      .expect("the read returns within 2 s")
      .unwrap()
      .unwrap()
  }

  #[tokio::test]
  async fn a_generation_miss_serves_the_previous_snapshot_patched_while_one_build_runs() {
    let home = tempfile::tempdir().unwrap();
    let store = incremental_store(home.path());
    let root = create_node(&store, "retained-root", None, TaskProfile::Manager).await;
    let store = Arc::new(store);
    store.enable_background_refresh();
    let first = store.tree_index().unwrap();
    let builds_before = store.task_tree_index_build_count();
    let added = create_node(&store, "retained-added", None, TaskProfile::Manager).await;
    assert!(
      store.task_tree_index.lock().unwrap().dirty_tree_sessions.contains(&added.id),
      "the new session is marked"
    );
    store.invalidate_tree_index();
    let (walks, released) = hold_walks_counted(&store);
    let both = HashSet::from([root.id.clone(), added.id.clone()]);

    let during = read_within(&store).await;
    assert_eq!(
      listed_ids(&during),
      both,
      "the miss serves the previous snapshot with the new session"
    );
    wait_until("the background build to start", || walks.load(Ordering::Acquire) == 1);
    let second = read_within(&store).await;
    assert_eq!(listed_ids(&second), both);
    assert_eq!(walks.load(Ordering::Acquire), 1, "a second miss joins the build in flight");

    released.store(true, Ordering::Release);
    wait_until("the background build to finish", || !store.tree_index_flight.in_flight());
    assert_eq!(walks.load(Ordering::Acquire), 1, "one walk ran for the generation");
    assert_eq!(store.task_tree_index_build_count(), builds_before + 1);
    let after = store.tree_index().unwrap();
    assert_eq!(listed_ids(&after), both);

    let reads = [&first, &during, &second, &after].map(|index| listed_ids(index));
    for pair in reads.windows(2) {
      assert!(pair[0].is_subset(&pair[1]), "a read drops no session that an earlier read listed");
    }
  }

  #[tokio::test]
  async fn a_first_build_without_a_snapshot_makes_its_reader_wait_for_the_complete_list() {
    let home = tempfile::tempdir().unwrap();
    let store = incremental_store(home.path());
    let a = create_node(&store, "first-a", None, TaskProfile::Manager).await;
    let b = create_node(&store, "first-b", None, TaskProfile::Manager).await;
    let store = Arc::new(store);
    store.enable_background_refresh();
    let hold = hold_walk(&store);
    let builds_before = store.task_tree_index_build_count();

    let reader = Arc::clone(&store);
    let read = tokio::task::spawn_blocking(move || reader.tree_index());
    wait_until("the first build to hold", || hold.reached.load(Ordering::Acquire));
    assert!(!read.is_finished(), "a reader waits while the first build runs");
    hold.released.store(true, Ordering::Release);
    let index = read.await.unwrap().unwrap();
    assert_eq!(listed_ids(&index), HashSet::from([a.id.clone(), b.id.clone()]));
    assert_eq!(store.task_tree_index_build_count(), builds_before + 1);
  }

  #[tokio::test]
  async fn a_failed_background_build_keeps_the_previous_snapshot_and_the_next_miss_builds_again() {
    let home = tempfile::tempdir().unwrap();
    let store = incremental_store(home.path());
    let root = create_node(&store, "failed-root", None, TaskProfile::Manager).await;
    let store = Arc::new(store);
    store.enable_background_refresh();
    store.tree_index().unwrap();
    let built_at = store.task_tree_generation.load(Ordering::Acquire);
    let added = create_node(&store, "failed-added", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let generation = store.task_tree_generation.load(Ordering::Acquire);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    store.tree_index_flight.set_walk_hook(move || {
      if counter.fetch_add(1, Ordering::AcqRel) == 0 {
        return Err(StoreError::new("injected background walk failure"));
      }
      Ok(())
    });
    let both = HashSet::from([root.id.clone(), added.id.clone()]);

    let served = read_within(&store).await;
    assert_eq!(listed_ids(&served), both);
    wait_until("the failed build to clear the flight", || {
      attempts.load(Ordering::Acquire) == 1 && !store.tree_index_flight.in_flight()
    });
    let kept =
      store.task_tree_index.lock().unwrap().cached.as_ref().map(|cached| cached.generation);
    assert_eq!(kept, Some(built_at), "the previous snapshot stays in service");

    let retry = read_within(&store).await;
    assert_eq!(listed_ids(&retry), both);
    wait_until("the next miss's build to publish", || {
      store
        .task_tree_index
        .lock()
        .unwrap()
        .cached
        .as_ref()
        .is_some_and(|cached| cached.generation == generation)
    });
    assert_eq!(attempts.load(Ordering::Acquire), 2, "the next miss starts a new build");
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
  async fn a_held_background_build_leaves_the_runtime_worker_free() {
    // The ticks the test waits for, and the real-time cap on that wait. The cap is shorter
    // than the walk hold's own patience (PATIENCE), so a worker that the held build blocks
    // fails here, not after the hold gives up.
    const TICKS: u64 = 10;
    const TICKER_CAP: Duration = Duration::from_secs(2);

    let home = tempfile::tempdir().unwrap();
    let store = incremental_store(home.path());
    create_node(&store, "runtime-root", None, TaskProfile::Manager).await;
    let store = Arc::new(store);
    store.enable_background_refresh();
    store.tree_index().unwrap();
    create_node(&store, "runtime-added", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let (walks, released) = hold_walks_counted(&store);

    let ticks = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&ticks);
    let ticker = tokio::spawn(async move {
      loop {
        counter.fetch_add(1, Ordering::AcqRel);
        tokio::time::sleep(Duration::from_millis(1)).await;
      }
    });
    read_within(&store).await;
    wait_until("the background build to start", || walks.load(Ordering::Acquire) == 1);
    let before = ticks.load(Ordering::Acquire);
    // The ticker is a task on the test's one runtime worker, so it advances only while the
    // held build leaves that worker free. The wait reads the clock directly: a tokio timer is
    // driven by that same worker, so a blocked worker would stall the timer too.
    let deadline = Instant::now() + TICKER_CAP;
    while ticks.load(Ordering::Acquire) < before + TICKS && Instant::now() < deadline {
      std::thread::sleep(Duration::from_millis(1));
    }
    let advanced = ticks.load(Ordering::Acquire) - before;
    assert!(advanced >= TICKS, "the ticker advanced {advanced} times while the build was held");
    assert_eq!(walks.load(Ordering::Acquire), 1, "the held build is the only walk");

    released.store(true, Ordering::Release);
    wait_until("the background build to finish", || !store.tree_index_flight.in_flight());
    ticker.abort();
  }

  /// Run one async store call on a private runtime, for a test thread that must block on the index or the lock.
  fn block_on_store<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .expect("a test runtime builds")
      .block_on(future)
  }

  #[tokio::test]
  async fn a_writer_that_waits_for_the_index_before_the_lock_leaves_the_lock_free() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "index-then-lock", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let hold = hold_leader(&store, || Ok(()));

    // The cold build's leader holds its walk open.
    let leader = spawn_snapshot(&store);
    wait_until("the leader to hold the build", || hold.reached.load(Ordering::Acquire));

    // A writer on the fixed path waits for the index before it asks for the control lock, so it
    // parks on the flight instead of holding the lock through the walk.
    let index_writer = {
      let store = Arc::clone(&store);
      std::thread::spawn(move || -> StoreResult<()> {
        let lock = store.control_lock_after_tree_index()?;
        block_on_store(async move {
          let guard = lock.await?;
          guard.release().await
        })
      })
    };
    wait_until("the index writer to wait on the build", || store.tree_index_flight.waiters() == 1);

    // A plain control-lock writer completes while the build is still held.
    let lock_writer = {
      let store = Arc::clone(&store);
      std::thread::spawn(move || -> StoreResult<()> {
        block_on_store(async move {
          let guard = store.control_lock().await;
          guard.release().await
        })
      })
    };
    join_within(lock_writer).unwrap().unwrap();

    hold.released.store(true, Ordering::Release);
    join_within(leader).unwrap().unwrap();
    join_within(index_writer).unwrap().unwrap();
  }
}
