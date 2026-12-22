//! Renewal of the task-tree index's age: the sweep that checks the home still holds the inputs the index was built from.
//!
//! A renewal reads the next slice of the home's sessions and compares each session's inputs with the index's record.
//! The sessions whose inputs moved, and the sessions the sessions directory added or dropped, are merged into a copy
//! of the snapshot. The copy and the renewed age are published in one swap, under the cache's lock. The renewal sets
//! no pending mark, so a reader that holds none does not wait for it and gets the snapshot it holds.
//!
//! The renewal leads the flight while it works, as a build does, so no merge or build runs beside it. A reader with its
//! own pending mark waits for the flight, as it waits for any build in flight.
//!
//! With the switch `USE_INCREMENTAL_TREE_INDEX` off, a renewal that finds a moved input reports false, and the caller
//! builds the index.

use std::collections::HashSet;
use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::event_types::FileIdentity;
use crate::path_error;
use crate::task_tree::{session_dir_names, tree_input_values};
use crate::task_tree_state::TreeIndexInput;
use crate::{Store, StoreResult};

/// The renewals one sweep takes to compare every session's inputs: each renewal reads the next slice of the home,
/// and a slice that holds renews the cached index's age. A home of any size therefore pays one slice per renewal,
/// and every session's inputs are compared once per sweep.
pub(crate) const TREE_INDEX_SWEEP_SLICES: usize = 10;

/// What one renewal's sweep found: the cursor the next renewal starts at, and the sessions whose inputs moved.
struct InputSweep {
  next_cursor: usize,
  moved: HashSet<String>,
}

impl Store {
  /// Renew the age of the cached index at `generation`, and report whether the index still serves.
  ///
  /// The moved sessions are merged into a copy of the snapshot with no lock held. The copy and the renewed age are then
  /// published under the cache's lock, only while the cache still holds the snapshot the copy was made from. A newer
  /// state at this generation (an own-write mark, an in-place input refresh, or another build) is kept as it is, and
  /// the renewal reports true. A session that the renewal did not merge still differs from the disk, so a later renewal
  /// finds it. The renewal reports false, and the caller builds the index, when the cache no longer holds `generation`,
  /// when the switch is off and a session moved, or when a moved session cannot be merged in place.
  pub(crate) fn renew_stale_tree_index(&self, generation: u64) -> StoreResult<bool> {
    let (cached, recorded_dir, cursor) = {
      let slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
      match slot.cached.as_ref() {
        Some(cached) if cached.generation == generation => {
          (Arc::clone(&cached.index), cached.sessions_dir, cached.sweep_cursor)
        }
        _ => return Ok(false),
      }
    };
    let current_dir = FileIdentity::read(&self.cfg.sessions_dir())?;
    let sweep = self.sweep_tree_inputs(
      &cached.inputs,
      recorded_dir.as_ref(),
      current_dir.as_ref(),
      cursor,
    )?;
    if !sweep.moved.is_empty() && !self.incremental_tree_index {
      return Ok(false);
    }
    let merged = if sweep.moved.is_empty() {
      None
    } else {
      let Some(index) = self.merged_copy_of_sessions(&cached, &sweep.moved)? else {
        return Ok(false);
      };
      Some(index)
    };
    #[cfg(test)]
    self.tree_index_flight.run_merge_hook();
    let mut guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    let slot = &mut *guard;
    let current = self.task_tree_generation.load(Ordering::Acquire) == generation;
    let Some(entry) =
      slot.cached.as_mut().filter(|entry| current && entry.generation == generation)
    else {
      return Ok(false);
    };
    // A newer state the cache now holds (an own-write mark, an in-place refresh or another build) is kept, unmerged.
    if !Arc::ptr_eq(&entry.index, &cached) {
      return Ok(true);
    }
    if let Some(index) = merged {
      entry.index = Arc::new(index);
    }
    entry.built_at = Instant::now();
    // The sweep proved that the names and the slice of inputs it read still match the record, except for the sessions
    // it merged, which now match too. So the identity it read holds. A later refresh whose stat matches that identity
    // compares the sessions' inputs alone. This holds even when a rollback has moved the identity since.
    entry.sessions_dir = current_dir;
    entry.sweep_cursor = sweep.next_cursor;
    Ok(true)
  }

  /// Compare the home with the inputs at `expected`: the session names when the sessions directory moved from the identity
  /// the renewal last proved, and then the next slice of sessions from `cursor` on.
  ///
  /// The directory walk runs only when the sessions directory's identity moved. A session directory that appears or leaves
  /// moves that identity, so the names it lists are the ones the home holds. A session directory the record lacks, or the
  /// record holds without a directory, is moved. The slice compares each session's two identities and marks the ones that
  /// differ.
  fn sweep_tree_inputs(
    &self,
    expected: &[TreeIndexInput],
    recorded_dir: Option<&FileIdentity>,
    current_dir: Option<&FileIdentity>,
    cursor: usize,
  ) -> StoreResult<InputSweep> {
    let sessions_dir = self.cfg.sessions_dir();
    let mut moved = HashSet::new();
    if current_dir != recorded_dir {
      let names = session_dir_names(&sessions_dir)?;
      let listed: HashSet<&str> = names.iter().map(String::as_str).collect();
      let recorded: HashSet<&str> =
        expected.iter().map(|input| input.session_id.as_str()).collect();
      moved.extend(listed.symmetric_difference(&recorded).map(|name| name.to_string()));
    }
    if expected.is_empty() {
      return Ok(InputSweep { next_cursor: 0, moved });
    }
    let dir = File::open(&sessions_dir).map_err(|error| path_error(&sessions_dir, error))?;
    let start = cursor % expected.len();
    let slice = expected.len().div_ceil(TREE_INDEX_SWEEP_SLICES).max(1);
    let end = (start + slice).min(expected.len());
    let mut relative = Vec::with_capacity(96);
    for input in &expected[start..end] {
      let values = tree_input_values(&dir, &input.session_id, &mut relative)?;
      if values.metadata != input.metadata || values.history != input.history {
        moved.insert(input.session_id.clone());
      }
    }
    Ok(InputSweep { next_cursor: if end == expected.len() { 0 } else { end }, moved })
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::Write;
  use std::sync::Arc;
  use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
  use std::thread;
  use std::time::{Duration, Instant};

  use serde_json::Value;

  use crate::Store;
  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::{create_node, make_store};
  use crate::tree_index_patch::tests::{assert_matches_cold_build, served_index, wait_for};

  /// Hold the sweep's merge after it has read the moved sessions and before it publishes. The hold reports `reached`,
  /// then waits until the test sets `released`. The wait is bounded, so a failing run cannot hang its merge thread.
  fn hold_merge(store: &Store) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    let reached = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));
    let (hold_reached, hold_released) = (Arc::clone(&reached), Arc::clone(&released));
    store.tree_index_flight.set_merge_hook(move || {
      hold_reached.store(true, AtomicOrdering::Release);
      let deadline = Instant::now() + Duration::from_secs(10);
      while !hold_released.load(AtomicOrdering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
      }
    });
    (reached, released)
  }

  /// Set a session's name on disk the way another process would, so the sweep sees the session move.
  fn rename_on_disk(store: &Store, session_id: &str, name: &str) {
    let path = store.metadata_path(session_id);
    let mut meta: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    meta["name"] = Value::String(name.to_string());
    fs::write(&path, serde_json::to_string(&meta).unwrap()).unwrap();
  }

  #[tokio::test]
  async fn an_external_edit_rebuilds_when_the_switch_is_off() {
    let home = tempfile::tempdir().unwrap();
    let mut store = make_store(home.path());
    let a = create_node(&store, "renew-off-a", None, TaskProfile::Manager).await;
    store.tree_index().unwrap();
    let generation = store.task_tree_generation.load(AtomicOrdering::Acquire);

    store.incremental_tree_index = false;
    let mut log =
      fs::OpenOptions::new().create(true).append(true).open(store.chat_events_path(&a.id)).unwrap();
    log
      .write_all(
        b"{\"id\":\"external-append\",\"type\":\"user\",\"content\":\"outside the server\"}\n",
      )
      .unwrap();
    drop(log);
    assert!(
      !store.renew_stale_tree_index(generation).unwrap(),
      "with the switch off, a moved input rebuilds the index"
    );
  }

  /// A reader during the sweep's merge gets the snapshot it holds, without waiting for the merge. The merge sets no
  /// pending mark, so the reader has no merge of its own to run.
  #[tokio::test]
  async fn a_reader_during_the_sweeps_merge_gets_the_snapshot_without_waiting() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let a = create_node(&store, "renew-read-a", None, TaskProfile::Manager).await;
    let before = served_index(&store);
    rename_on_disk(&store, &a.id, "renamed during the merge");
    store.enable_tree_index_background_refresh();
    let (reached, released) = hold_merge(&store);
    store.expire_tree_index_for_test();

    let stale = store.tree_index().unwrap();
    assert!(Arc::ptr_eq(&stale, &before), "the stale read serves the snapshot it finds");
    wait_for("the sweep to hold its merge", || reached.load(AtomicOrdering::Acquire));

    let reader = {
      let store = Arc::clone(&store);
      thread::spawn(move || store.tree_index_until(&mut || false))
    };
    wait_for("the reader to answer or wait", || {
      reader.is_finished() || store.tree_index_flight.waiters() > 0
    });
    assert_eq!(store.tree_index_flight.waiters(), 0, "the reader does not wait for the merge");
    let during = reader.join().unwrap().unwrap().unwrap();
    assert!(
      Arc::ptr_eq(&during, &before),
      "the reader gets the snapshot the merge has not replaced"
    );
    assert!(
      !store.task_tree_index.lock().unwrap().has_pending_marks(),
      "the merge sets no pending mark"
    );

    released.store(true, AtomicOrdering::Release);
    wait_for("the merge to publish", || !store.tree_index_flight.in_flight());
    let served = served_index(&store);
    assert!(!Arc::ptr_eq(&served, &before), "the publish replaces the snapshot");
    assert_eq!(store.task_tree_index_build_count(), 1, "the merge publishes without a build");
    assert_eq!(served.metas[&a.id].name, "renamed during the merge");
    assert_matches_cold_build(&store, &served);
  }

  /// An own write that lands during the sweep's merge stays pending, and the next read merges it. The sweep's merge is
  /// published too, so the session it moved shows its edit as well.
  #[tokio::test]
  async fn an_own_write_during_the_sweeps_merge_is_visible_in_the_next_read() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(make_store(home.path()));
    let a = create_node(&store, "renew-own-a", None, TaskProfile::Manager).await;
    let b = create_node(&store, "renew-own-b", None, TaskProfile::Manager).await;
    let before = served_index(&store);
    let generation = store.task_tree_generation.load(AtomicOrdering::Acquire);
    // With two sessions the first renewal's slice is the first session in id order, the one that moves.
    let (moved, own) =
      if a.id < b.id { (a.id.clone(), b.id.clone()) } else { (b.id.clone(), a.id.clone()) };
    rename_on_disk(&store, &moved, "renamed by another process");
    store.enable_tree_index_background_refresh();
    let (reached, released) = hold_merge(&store);
    store.expire_tree_index_for_test();

    store.tree_index().unwrap();
    wait_for("the sweep to hold its merge", || reached.load(AtomicOrdering::Acquire));
    // The own write lands while the merge holds: its metadata, then its mark.
    store
      .mutate_fresh(&own, false, true, |meta| {
        meta.name = "renamed by an own write".to_string();
        Ok(true)
      })
      .await
      .unwrap();
    store.invalidate_tree_index_session(&own);

    released.store(true, AtomicOrdering::Release);
    wait_for("the merge to publish", || !store.tree_index_flight.in_flight());
    let published = store
      .cached_tree_index_at(generation)
      .expect("the renewal keeps the cache at its generation");
    assert!(!Arc::ptr_eq(&published, &before), "the renewal publishes its merged copy");
    assert!(
      store.task_tree_index.lock().unwrap().dirty_tree_sessions.contains(&own),
      "the publish keeps the own mark"
    );
    let served = served_index(&store);
    assert_eq!(
      store.task_tree_index_build_count(),
      1,
      "neither the merge nor the own write builds"
    );
    assert_eq!(
      served.metas[&own].name, "renamed by an own write",
      "the next read merges the own write"
    );
    assert_eq!(
      served.metas[&moved].name, "renamed by another process",
      "the sweep's merge is published too"
    );
    assert_matches_cold_build(&store, &served);
  }
}
