//! Read-only task-tree probes for the pending-wake check, plus the test seam that observes the page-row lock.

use std::collections::HashSet;
use std::sync::atomic::Ordering;

use crate::metadata::SessionStatus;
use crate::read_set;
use crate::task_tree::{NodeReads, TASK_DESCENDANT_NODE_LIMIT};
use crate::{Store, StoreError, StoreResult, TaskTreeSnapshot};

impl TaskTreeSnapshot {
  /// Whether this snapshot judges the node archived, counting an archived ancestor as the tree page does.
  pub fn archived(&self, session_id: &str) -> StoreResult<bool> {
    read_set::widen();
    self
      .index
      .archive_by_id
      .get(session_id)
      .copied()
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))
  }

  /// Whether any descendant of `session_id` is active — running, or holding a queued run that can still start —
  /// walking open and closed descendants and stopping at the first active one. The pending-wake check pays for this
  /// walk only when the descendant's parent is archived.
  pub fn has_active_descendant(&self, store: &Store, session_id: &str) -> StoreResult<bool> {
    if !self.index.metas.contains_key(session_id) {
      return Err(StoreError::not_found(format!("task {session_id} not found")));
    }
    let mut reads = NodeReads::new(store);
    let mut seen = HashSet::from([session_id.to_string()]);
    let mut stack = self.child_ids(Some(session_id)).to_vec();
    let mut open_count = 0;
    while let Some(next) = stack.pop() {
      if !seen.insert(next.clone()) {
        return Err(StoreError::conflict(vec![format!("task relation cycle through {next}")]));
      }
      if self.meta(&next)?.status != SessionStatus::Archived && !self.archived(&next)? {
        open_count += 1;
        if open_count > TASK_DESCENDANT_NODE_LIMIT {
          return Err(StoreError::conflict(vec![format!(
            "subtree of {session_id} exceeds {TASK_DESCENDANT_NODE_LIMIT} non-archived nodes"
          )]));
        }
      }
      if reads.activity(&next)?.is_active() {
        return Ok(true);
      }
      stack.extend(self.child_ids(Some(&next)).iter().cloned());
    }
    Ok(false)
  }
}

impl Store {
  /// Count tree page lock acquisitions since the store opened.
  pub fn tree_rows_lock_count(&self) -> u64 {
    self.tree_rows_lock_acquisitions.load(Ordering::Relaxed)
  }

  /// Run `held` while holding the page lock of `parent_id`, in a cross-crate test that proves a reader does or
  /// does not wait for it.
  #[cfg(any(test, feature = "write-faults"))]
  pub fn with_tree_page_locked_for_test(&self, parent_id: Option<&str>, held: impl FnOnce()) {
    let arrival = self.tree_page_locks.arrive(parent_id);
    let _turn = arrival.wait();
    self.tree_rows_lock_acquisitions.fetch_add(1, Ordering::Relaxed);
    held();
  }
}
