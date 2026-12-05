//! The rows whose check runs now. A row's JSON reports a check in progress from this set, and the guard clears the row
//! when the check's task ends on every path.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

static CHECKING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// The guard that marks a row as checking until it drops, on every path.
pub(crate) struct CheckGuard(String);

impl CheckGuard {
  pub(crate) fn start(id: &str) -> Self {
    CHECKING.lock().expect("the checking set is never poisoned").insert(id.to_string());
    CheckGuard(id.to_string())
  }
}

impl Drop for CheckGuard {
  fn drop(&mut self) {
    CHECKING.lock().expect("the checking set is never poisoned").remove(&self.0);
  }
}

/// Whether the row `id` has a check in progress.
pub(crate) fn is_checking(id: &str) -> bool {
  CHECKING.lock().expect("the checking set is never poisoned").contains(id)
}
