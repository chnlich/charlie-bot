//! The task-tree index's first build, started at the scheduler's start stage while startup goes
//! on. Startup does not wait for it, and it does not wait for a request. A request that arrives
//! during the build waits for this one and starts no second.
//!
//! The switch `USE_TREE_INDEX_PREWARM` turns it off; the first read of the index then builds it.

use std::io;
use std::sync::Arc;
use std::thread::Builder;
#[cfg(debug_assertions)]
use std::time::{Duration, Instant};

use charliebot_core::env_switch;
use charliebot_core::logging::STORE_LOG_TARGET;

use crate::Store;
#[cfg(debug_assertions)]
use crate::{StoreError, StoreResult};

const USE_TREE_INDEX_PREWARM: &str = "USE_TREE_INDEX_PREWARM";

impl Store {
  /// Build the index on a thread of its own, unless the switch is off.
  pub fn spawn_tree_index_prewarm(self: &Arc<Self>) -> io::Result<()> {
    if !env_switch::on_unless_off(USE_TREE_INDEX_PREWARM) {
      return Ok(());
    }
    let store = Arc::clone(self);
    Builder::new().name("task-tree-index-prewarm".to_string()).spawn(move || {
      if let Err(error) = store.tree_index() {
        tracing::warn!(target: STORE_LOG_TARGET, %error, "tree_index_prewarm_failed");
      }
    })?;
    Ok(())
  }
}

/// Hold every index build for the debug-only delay `CHARLIEBOT_TEST_TREE_INDEX_BUILD_DELAY_MS`
/// names, so a test can see the port open while a build still runs. A stop request ends the hold
/// early, and the build then reports no index.
#[cfg(debug_assertions)]
pub(crate) fn wait_test_index_build_delay(
  should_stop: &mut impl FnMut() -> bool,
) -> StoreResult<bool> {
  const DELAY_ENV: &str = "CHARLIEBOT_TEST_TREE_INDEX_BUILD_DELAY_MS";
  let Ok(value) = std::env::var(DELAY_ENV) else {
    return Ok(true);
  };
  let delay_ms = value
    .parse::<u64>()
    .map_err(|error| StoreError::new(format!("parsing {DELAY_ENV}: {error}")))?;
  if delay_ms == 0 {
    return Ok(true);
  }
  tracing::info!(
    target: charliebot_core::logging::STORE_LOG_TARGET,
    delay_ms,
    "task_tree_index_build_test_delay"
  );
  let deadline = Instant::now() + Duration::from_millis(delay_ms);
  while Instant::now() < deadline {
    if should_stop() {
      return Ok(false);
    }
    std::thread::sleep(Duration::from_millis(50).min(deadline - Instant::now()));
  }
  Ok(!should_stop())
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::sync::atomic::{AtomicBool, Ordering};
  use std::time::{Duration, Instant};

  use charliebot_core::env_switch;

  use super::USE_TREE_INDEX_PREWARM;
  use crate::StoreError;
  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::{create_node, make_store};

  /// The longest a test waits for another thread to reach a point.
  const PATIENCE: Duration = Duration::from_secs(10);

  fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
      assert!(Instant::now() < deadline, "timed out waiting for {what}");
      std::thread::sleep(Duration::from_millis(1));
    }
  }

  #[tokio::test]
  async fn the_prewarm_build_runs_beside_startup_and_a_reader_joins_it() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "prewarm-root", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    let enabled = env_switch::on_unless_off(USE_TREE_INDEX_PREWARM);

    // Hold the build's publish open so a reader can arrive while it still runs.
    let reached = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    {
      let (reached, released) = (Arc::clone(&reached), Arc::clone(&released));
      store.tree_index_flight.set_walk_hook(move || {
        reached.store(true, Ordering::Release);
        wait_until("the test to release the walk", || released.load(Ordering::Acquire));
        Ok(())
      });
    }
    store.spawn_tree_index_prewarm().unwrap();
    if !enabled {
      assert!(!store.tree_index_flight.in_flight(), "the switch off spawns no build");
      return;
    }
    wait_until("the prewarm build to reach its publish", || reached.load(Ordering::Acquire));
    assert!(store.tree_index_flight.in_flight(), "the prewarm build runs without a request");

    let reader = {
      let store = Arc::clone(&store);
      std::thread::spawn(move || store.task_tree_snapshot())
    };
    wait_until("the reader to wait", || store.tree_index_flight.waiters() == 1);
    assert_eq!(
      store.task_tree_index_build_count(),
      builds_before,
      "the waiting reader starts no second build"
    );

    released.store(true, Ordering::Release);
    let snapshot = reader.join().expect("the reader thread finishes");
    assert!(snapshot.is_ok(), "the reader receives the index the prewarm build published");
    wait_until("the prewarm build to publish", || {
      store.task_tree_index_build_count() == builds_before + 1
    });
    assert!(!store.tree_index_flight.in_flight());
    assert!(
      store.task_tree_index.lock().unwrap().cached.is_some(),
      "the joined build publishes its index"
    );
  }

  #[tokio::test]
  async fn a_failed_prewarm_build_leaves_no_index_and_the_next_read_rebuilds() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    create_node(&store, "prewarm-fail-root", None, TaskProfile::Manager).await;
    store.invalidate_tree_index();
    let builds_before = store.task_tree_index_build_count();
    if !env_switch::on_unless_off(USE_TREE_INDEX_PREWARM) {
      return;
    }

    // The first build's publish fails; a later build succeeds.
    let started = Arc::new(AtomicBool::new(false));
    let fail = Arc::new(AtomicBool::new(true));
    {
      let (started, fail) = (Arc::clone(&started), Arc::clone(&fail));
      store.tree_index_flight.set_walk_hook(move || {
        started.store(true, Ordering::Release);
        if fail.swap(false, Ordering::AcqRel) {
          return Err(StoreError::new("injected publish failure"));
        }
        Ok(())
      });
    }

    store.spawn_tree_index_prewarm().unwrap();
    wait_until("the prewarm build to run", || started.load(Ordering::Acquire));
    wait_until("the failed build to clear the flight", || !store.tree_index_flight.in_flight());
    assert_eq!(
      store.task_tree_index_build_count(),
      builds_before,
      "a failed build publishes no index"
    );
    assert!(
      store.task_tree_index.lock().unwrap().cached.is_none(),
      "a failed build leaves no half index"
    );

    store.tree_index().unwrap();
    assert_eq!(
      store.task_tree_index_build_count(),
      builds_before + 1,
      "the next read builds the index"
    );
    assert!(store.task_tree_index.lock().unwrap().cached.is_some());
  }
}
