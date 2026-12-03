//! The switch of the task-tree index's incremental patching.
//!
//! This module imports neither `store` nor `task_tree`, so the store can read the switch at open without a module cycle.
//! The patching itself lives in `tree_index_patch`.

use crate::tree_index_flight_state::switch_on;

/// The environment switch for single-session incremental patching of the index. Unset means on; `0` or `false` (any
/// case) means a single-session mutation clears the whole index, as it did before the patch.
pub(crate) const USE_INCREMENTAL_TREE_INDEX: &str = "USE_INCREMENTAL_TREE_INDEX";

/// Whether the store patches the index incrementally, read from the environment.
pub(crate) fn incremental_tree_index_on() -> bool {
  switch_on(std::env::var_os(USE_INCREMENTAL_TREE_INDEX).as_deref())
}
