//! The realpath memo of one sweep stage. A process-table read resolves each path the kernel reports for every same-uid
//! process: its mapped files, its open files, its working directory, root and executable, and the path arguments of its
//! command line. The same raw path recurs in every read a stage makes, so the memo keeps each raw path's resolution for
//! the stage that owns it. A symbolic link that a raw path crosses and that is retargeted during the stage keeps the
//! target it had at its first read.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use charliebot_core::paths;

/// The resolutions of one stage, keyed by the raw path's bytes. Shared by the threads of a process-table read.
#[derive(Default)]
pub(crate) struct RealpathMemo {
  resolved: RwLock<HashMap<Box<[u8]>, Arc<Path>>>,
}

impl RealpathMemo {
  /// The realpath of `raw`, resolved once for the stage.
  pub(crate) fn resolve(&self, raw: &[u8]) -> Arc<Path> {
    self.resolve_all(&[raw]).remove(0)
  }

  /// The realpath of each raw path in `raws`, in order. The lock is taken once to read the hits and once to store the
  /// misses, so one call costs two lock operations however many paths it names. A miss is resolved outside the lock,
  /// so another caller may store the same raw path first; every caller then returns the stored value.
  pub(crate) fn resolve_all<R: AsRef<[u8]>>(&self, raws: &[R]) -> Vec<Arc<Path>> {
    self.resolve_all_with(raws, |raw| paths::realpath(Path::new(OsStr::from_bytes(raw))))
  }

  /// `resolve_all` with the realpath of a miss supplied by `realpath_of`, so a test can run another caller's store
  /// between this caller's read and its write.
  fn resolve_all_with<R: AsRef<[u8]>>(
    &self,
    raws: &[R],
    realpath_of: impl Fn(&[u8]) -> PathBuf,
  ) -> Vec<Arc<Path>> {
    let mut resolved: Vec<Option<Arc<Path>>> = {
      let known = self.resolved.read().expect("the realpath memo lock is not poisoned");
      raws.iter().map(|raw| known.get(raw.as_ref()).cloned()).collect()
    };
    let fresh: Vec<(usize, Arc<Path>)> = raws
      .iter()
      .enumerate()
      .filter(|(index, _)| resolved[*index].is_none())
      .map(|(index, raw)| (index, realpath_of(raw.as_ref()).into()))
      .collect();
    if !fresh.is_empty() {
      let mut known = self.resolved.write().expect("the realpath memo lock is not poisoned");
      for (index, path) in fresh {
        // The first value stored for a raw path is the stage's resolution, so this caller returns it too.
        let stored = known.entry(raws[index].as_ref().into()).or_insert(path);
        resolved[index] = Some(Arc::clone(stored));
      }
    }
    resolved.into_iter().map(|slot| slot.expect("every raw path is resolved above")).collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_raced_miss_returns_the_value_stored_first() {
    let memo = RealpathMemo::default();
    let raw: &[u8] = b"/tmp/shared";
    // Another caller stores its resolution after this caller's read and before its write.
    let resolved = memo.resolve_all_with(&[raw], |raw| {
      memo
        .resolved
        .write()
        .expect("the realpath memo lock is not poisoned")
        .insert(raw.into(), Arc::from(Path::new("/first")));
      PathBuf::from("/second")
    });
    assert_eq!(&*resolved[0], Path::new("/first"));
    assert_eq!(&*memo.resolve(raw), Path::new("/first"));
  }
}
