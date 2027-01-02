//! The [`Store`] side of [`crate::read_set`]: where an operation's read set begins, and the reads that an index answer
//! stands for. `read_set` stays a leaf that the store's modules note their logs in.

use crate::Store;
use crate::read_set;
use crate::task_tree_state::TreeIndex;

impl Store {
  /// Run `work` with its releases waiting only for the logs it touched, and failing on every rollback and refused job since this
  /// call. The wait for the database's commits covers every queued job, not only those of the touched sessions.
  pub fn narrowed<F: Future>(&self, work: F) -> impl Future<Output = F::Output> + use<F> {
    read_set::scope(self.append_syncs.since(), work)
  }

  /// The index build's archive verdict of a node. It states the histories of the node and its ancestors, so their logs
  /// count as read.
  pub(crate) fn indexed_archived(&self, index: &TreeIndex, session_id: &str) -> Option<bool> {
    let archived = *index.archive_by_id.get(session_id)?;
    let parent = |node: &&str| index.metas.get(*node)?.task_parent_id.as_deref();
    for node in std::iter::successors(Some(session_id), parent).take(index.metas.len()) {
      self.chat_events_path(node);
    }
    Some(archived)
  }
}
