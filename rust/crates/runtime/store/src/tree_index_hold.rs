//! A hold on the task-tree index's age, for the node passes of the startup walk.
//!
//! A cached index serves for [`crate::task_tree::TREE_INDEX_TTL`]. Past that age the next read rebuilds it, because an
//! edit that bypassed the store may have landed. A stale index serves while a background thread rebuilds it only once
//! the store has that refresh enabled, and the server enables it after boot recovery. During the walk each read past
//! the TTL therefore rebuilds the whole index on its own thread, so a walk that outlasts the TTL builds it a second
//! time.
//!
//! [`hold_tree_index_age`] keeps a cached index serving while its generation holds. Every in-process write still moves
//! the generation or patches the index, so the held reads see those writes. An edit that bypassed the store and landed
//! after the index was built is missing from the held reads until the hold ends and the next read past the TTL rebuilds
//! the index. The hold covers the future's own task only.

use std::future::Future;
use std::pin::Pin;

tokio::task_local! {
  static TREE_INDEX_AGE_HELD: ();
}

/// Run `future` with the task-tree index's age held for its task.
///
/// The future is boxed so that the caller's future holds a pointer rather than the pass's state. Inline, the extra
/// wrapper grows the boot walk's future enough to overflow the default 2 MB stack of a debug-build test thread.
pub fn hold_tree_index_age<'a, T: Send + 'a>(
  future: impl Future<Output = T> + Send + 'a,
) -> Pin<Box<dyn Future<Output = T> + Send + 'a>> {
  Box::pin(TREE_INDEX_AGE_HELD.scope((), future))
}

/// Whether the running task holds the index's age.
pub(crate) fn tree_index_age_held() -> bool {
  TREE_INDEX_AGE_HELD.try_with(|()| ()).is_ok()
}
