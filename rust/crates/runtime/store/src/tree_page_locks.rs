//! One lock per tree parent: concurrent pages of one parent share one row computation, and a page of
//! another parent never waits for it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The locks, keyed by the page's parent; `None` is the root page. An entry lives as long as the store, so
/// the map holds at most one per session.
#[derive(Default)]
pub(crate) struct TreePageLocks(Mutex<HashMap<Option<String>, Arc<Mutex<()>>>>);

impl TreePageLocks {
  /// The lock of `parent_id`'s pages.
  pub(crate) fn of(&self, parent_id: Option<&str>) -> Arc<Mutex<()>> {
    let mut locks = self.0.lock().expect("tree page locks mutex is not poisoned");
    Arc::clone(locks.entry(parent_id.map(str::to_string)).or_default())
  }
}
