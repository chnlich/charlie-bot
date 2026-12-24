//! The task-tree index's first build, started once the server's port is open. Startup does not wait for it, and it does
//! not wait for a request. A request that arrives during the build waits for this one and starts no second.
//!
//! The switch `USE_TREE_INDEX_PREWARM` turns it off; the first read of the index then builds it.

use std::io;
use std::sync::Arc;
use std::thread::Builder;

use charliebot_core::env_switch;
use charliebot_core::logging::STORE_LOG_TARGET;

use crate::Store;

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
