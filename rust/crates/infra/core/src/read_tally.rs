//! The files a process reads, counted for the switch's prewarm output. Off until [`start`]; each read primitive of the
//! boot and listing paths notes its path with [`note`],
//! which is also where [`crate::read_pace`] holds them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

static ON: AtomicBool = AtomicBool::new(false);
static SEEN: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Start counting.
pub fn start() {
  *SEEN.lock().unwrap_or_else(PoisonError::into_inner) = Some(HashSet::new());
  ON.store(true, Ordering::Release);
}

/// Record that the file at `path` is being read.
pub fn note(path: &Path) {
  if !ON.load(Ordering::Acquire) {
    return;
  }
  // Each counted read is a point where a paced process may wait.
  crate::read_pace::wait();
  if let Some(seen) = SEEN.lock().unwrap_or_else(PoisonError::into_inner).as_mut()
    && !seen.contains(path)
  {
    seen.insert(path.to_path_buf());
  }
}

/// The count of distinct files noted since the last [`start`] or `take`; counting goes on.
pub fn take() -> usize {
  SEEN
    .lock()
    .unwrap_or_else(PoisonError::into_inner)
    .as_mut()
    .map_or(0, |seen| std::mem::take(seen).len())
}
