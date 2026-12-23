//! Sidebar contributions: what a feature adds to sidebar rows and to session housekeeping. The session store names
//! no feature; it asks the registered contributions at three moments.
//! The sidebar probe reads `row_flags` and watches `watched_files`, a fork or an elone calls `copy_on_fork`, and the
//! sidebar listings call `view` and `roots_view`.

use std::path::Path;

use charliebot_store::Store;
use charliebot_store::metadata::SessionMetadata;

/// One feature's sidebar contribution. Every method defaults to adding nothing.
pub trait SidebarContribution: Send + Sync {
  /// Paths relative to the session directory that `row_flags` reads. The probe re-runs `row_flags` only when one of
  /// them, or another probe input, changed.
  fn watched_files(&self) -> &'static [&'static str] {
    &[]
  }

  /// The sidebar flags this feature sets on one session's row, read from `store` and the session's directory. A
  /// corrupt file yields no flag and does not fail.
  fn row_flags(&self, _store: &Store, _session_id: &str) -> Vec<(&'static str, bool)> {
    Vec::new()
  }

  /// The copy of this feature's files from the parent's session directory into the child's.
  fn copy_on_fork(&self, _parent_dir: &Path, _child_dir: &Path) -> anyhow::Result<()> {
    Ok(())
  }

  /// The key of the sidebar view this feature adds, or `None`. The view exists whether or not a session roots it.
  fn view(&self) -> Option<&'static str> {
    None
  }

  /// Whether `meta` is a root of this feature's view. A view lists its roots and every row below them.
  fn roots_view(&self, _meta: &SessionMetadata) -> bool {
    false
  }
}
