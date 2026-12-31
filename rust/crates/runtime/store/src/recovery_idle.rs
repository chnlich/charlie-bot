//! The startup recovery walk's fill of the task-tree activity memo.

use crate::Store;
use crate::task_tree_state::TaskTreeActivity;

impl Store {
  /// Record the startup walk's proven skip as the node's idle activity verdict, so the first
  /// task-tree page reads no run records for it. It may only be called before the server port opens.
  ///
  /// The walk skips a node only when its task is closed, its durable files are unchanged and every
  /// run record ended, so the verdict a page would derive is idle. The entry keys on the same
  /// run-record generation and history identity a derived verdict holds: a run-record write or a
  /// history append after this call misses it. A node whose history identity cannot be read stays
  /// unfilled and derives as before.
  pub fn note_recovery_idle(&self, session_id: &str) {
    let identity = match self.history_identity(session_id) {
      Ok(identity) => identity,
      Err(error) => {
        tracing::warn!(session_id, error = %error, "task_tree_recovery_idle_unfilled");
        return;
      }
    };
    let session_gen = self.session_records_generation(session_id);
    self.memoize_activity(
      session_id,
      identity,
      session_gen,
      TaskTreeActivity {
        has_running_tasks: false,
        work_state: "idle".to_string(),
        has_queued_start: false,
      },
    );
  }
}
