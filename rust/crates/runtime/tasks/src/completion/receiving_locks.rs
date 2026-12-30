//! The locks of an archive's commit: every session that it closes as a receiver of places, then control.

use charliebot_store::{ControlGuard, PlaceGuard, RECEIVING_SESSION, StoreResult};

use super::TaskCompletion;

impl TaskCompletion {
  /// Take the receiving lock of every session in `subtree`, then the control lock. An incoming move can still be copying
  /// inputs before it publishes the listener file. When the tree changed during the wait, `subtree` takes its new
  /// members and both takes run again.
  pub(super) async fn lock_archive_commit(
    &self,
    session_id: &str,
    subtree: &mut Vec<String>,
  ) -> StoreResult<(PlaceGuard, ControlGuard)> {
    let store = self.store();
    loop {
      let targets =
        store.place_locks(subtree.iter().map(|id| (RECEIVING_SESSION, id.as_str()))).await;
      let guard = store
        .control_lock_after_tree_index_with_facts(
          &subtree.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await?;
      let current = self.subtree_ids(session_id)?;
      if current == *subtree {
        return Ok((targets, guard));
      }
      guard.release().await?;
      *subtree = current;
    }
  }
}
