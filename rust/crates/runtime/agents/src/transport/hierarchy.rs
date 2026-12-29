//! Opening a cgroup directory as a hierarchy root, on the host's cgroupfs or on a test's plain directory tree.

use std::io;
use std::path::Path;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};

use cgfs::Hierarchy;

/// Open `path` as a cgroup hierarchy root, which a delegated subtree is.
pub(super) fn open_hierarchy(path: &Path) -> io::Result<Hierarchy> {
  #[cfg(any(test, feature = "test-support"))]
  if is_fake_hierarchy() {
    // SAFETY: unit tests and the tests that call `use_fake_cgroup_hierarchy` pass a private temporary directory that
    // stands in for cgroupfs. The server never turns the flag on.
    return unsafe { Hierarchy::open_for_test(path) };
  }
  Hierarchy::open(path)
}

/// Set for a test tree. The tests' temporary directories hold the control files a cgroupfs
/// would publish, but they are not cgroup2.
#[cfg(any(test, feature = "test-support"))]
static FAKE_HIERARCHY: AtomicBool = AtomicBool::new(false);

/// Mark this process's cgroup bases as fake test trees. Integration tests call this before their first cgroup call.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn use_fake_cgroup_hierarchy() {
  FAKE_HIERARCHY.store(true, Ordering::Relaxed);
}

/// Whether the cgroup handles name a test tree.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn is_fake_hierarchy() -> bool {
  cfg!(test) || FAKE_HIERARCHY.load(Ordering::Relaxed)
}
