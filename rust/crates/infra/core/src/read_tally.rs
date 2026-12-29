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

#[cfg(feature = "test-support")]
type Watch = (PathBuf, Box<dyn Fn() + Send>);

#[cfg(feature = "test-support")]
static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());

/// Run `hook` at every later noted read of the file at `path`, on the reading thread. The hook must note no read.
#[cfg(feature = "test-support")]
pub fn watch(path: PathBuf, hook: impl Fn() + Send + 'static) {
  WATCHES.lock().unwrap_or_else(PoisonError::into_inner).push((path, Box::new(hook)));
}

/// Record that the file at `path` is being read.
pub fn note(path: &Path) {
  #[cfg(feature = "test-support")]
  for (watched, hook) in WATCHES.lock().unwrap_or_else(PoisonError::into_inner).iter() {
    if watched == path {
      hook();
    }
  }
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
