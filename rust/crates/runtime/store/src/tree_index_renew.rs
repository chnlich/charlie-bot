//! Renewal of the task-tree index's age: the sweep that checks the home still holds the inputs the index was built from.
//!
//! A renewal reads the next slice of the home's sessions and compares each session's inputs with the index's record. A
//! session whose inputs moved, and a session that the sessions directory added or dropped, is marked dirty in the cache
//! slot, under the same lock that renews the age. The next read merges the marks into the snapshot, as it merges a
//! single-session mutation. So an edit that another process made costs a merge of its session, not a walk of the home.
//!
//! With the switch `USE_INCREMENTAL_TREE_INDEX` off, a renewal that finds a moved input reports false, and the caller
//! builds the index.

use std::collections::HashSet;
use std::fs::File;
use std::sync::Arc;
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
  /// Renew the age of the cached index at `generation`, and report whether it did.
  ///
  /// The sessions that moved are marked dirty in the same lock that renews the age, so the next read merges them. The
  /// renewal reports false, and the caller builds the index, when the cache no longer holds `generation`, when the home
  /// cannot be read, or when the switch is off and a session moved.
  pub(crate) fn renew_stale_tree_index(&self, generation: u64) -> bool {
    let (cached, recorded_dir, cursor) = {
      let slot = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
      match slot.cached.as_ref() {
        Some(cached) if cached.generation == generation => {
          (Arc::clone(&cached.index), cached.sessions_dir, cached.sweep_cursor)
        }
        _ => return false,
      }
    };
    let current_dir = match FileIdentity::read(&self.cfg.sessions_dir()) {
      Ok(identity) => identity,
      Err(_) => return false,
    };
    let Ok(sweep) = self.sweep_tree_inputs(&cached.inputs, recorded_dir.as_ref(), current_dir.as_ref(), cursor) else {
      return false;
    };
    if !sweep.moved.is_empty() && !self.incremental_tree_index {
      return false;
    }
    let mut guard = self.task_tree_index.lock().expect("task tree index mutex is not poisoned");
    let slot = &mut *guard;
    match slot.cached.as_mut() {
      Some(entry) if entry.generation == generation && Arc::ptr_eq(&entry.index, &cached) => {
        entry.built_at = Instant::now();
        // The sweep proved that the names and the slice of inputs it read still match the record, except for the sessions
        // it marked. So the identity it read holds for them. A later refresh whose stat matches that identity compares
        // the sessions' inputs alone. This holds even when a rollback has moved the identity since.
        entry.sessions_dir = current_dir;
        entry.sweep_cursor = sweep.next_cursor;
        slot.dirty_tree_sessions.extend(sweep.moved);
        true
      }
      _ => false,
    }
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
      let recorded: HashSet<&str> = expected.iter().map(|input| input.session_id.as_str()).collect();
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
  use std::sync::atomic::Ordering as AtomicOrdering;

  use crate::metadata::TaskProfile;
  use crate::task_tree::tests::{create_node, make_store};

  #[tokio::test]
  async fn an_external_edit_rebuilds_when_the_switch_is_off() {
    let home = tempfile::tempdir().unwrap();
    let mut store = make_store(home.path());
    let a = create_node(&store, "renew-off-a", None, TaskProfile::Manager).await;
    store.tree_index().unwrap();
    let generation = store.task_tree_generation.load(AtomicOrdering::Acquire);

    store.incremental_tree_index = false;
    let mut log = fs::OpenOptions::new().create(true).append(true).open(store.chat_events_path(&a.id)).unwrap();
    log.write_all(b"{\"id\":\"external-append\",\"type\":\"user\",\"content\":\"outside the server\"}\n").unwrap();
    drop(log);
    assert!(!store.renew_stale_tree_index(generation), "with the switch off, a moved input rebuilds the index");
  }
}
