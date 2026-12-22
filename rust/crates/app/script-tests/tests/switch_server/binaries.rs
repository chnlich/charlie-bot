//! The fake binaries in release and server directories: one stored copy of each per test process, hard-linked to every
//! place that holds it. The binaries are large and the temporary directory can be memory, so a copy per directory would
//! fill the host. A link shares its bytes with the stored copy, so a test replaces a linked file and never writes into
//! it: `copy_file` and `write_executable` remove their destination first.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use charliebot_shell_harness::{self as harness, TempRoot};

/// The store while someone holds it. It is removed with its last holder, and the links made from it keep their bytes.
static STORE: Mutex<Weak<TempRoot>> = Mutex::new(Weak::new());

/// The store of this process. A holder keeps the stored copies, so a later `link` does not copy again.
pub fn hold() -> Arc<TempRoot> {
  let mut store = STORE.lock().unwrap_or_else(PoisonError::into_inner);
  store.upgrade().unwrap_or_else(|| {
    let root = Arc::new(TempRoot::owned("switch-binaries-"));
    *store = Arc::downgrade(&root);
    root
  })
}

/// A regular file at `to` with the bytes and mode of the built `binary`, in place of any file there.
pub fn link(binary: &Path, to: &Path) {
  let store = hold();
  let stored = store.path().join(binary.file_name().expect("a binary file name"));
  {
    let _one_copy = STORE.lock().unwrap_or_else(PoisonError::into_inner);
    if !stored.is_file() {
      harness::copy_file(binary, &stored);
    }
  }
  match fs::remove_file(to) {
    Err(error) if error.kind() != ErrorKind::NotFound => panic!("remove {}: {error}", to.display()),
    _ => {}
  }
  fs::hard_link(&stored, to)
    .unwrap_or_else(|error| panic!("link {} to {}: {error}", stored.display(), to.display()));
}
