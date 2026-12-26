//! The session directories that can hold a pending trigger, kept in memory so that a frequent reader opens only those
//! instead of every session on disk. The process that serves a home is its one trigger writer
//! ([`crate::trigger_files::write_trigger`]), so one walk of the home plus every later pending write names them all.
//! A directory stays listed after its triggers end; reading it then finds nothing pending.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use crate::lock::lock;

/// What one sessions directory holds: the listed session directories, and whether a walk of the directory is in them.
#[derive(Default)]
struct Listed {
  sessions: BTreeSet<PathBuf>,
  walked: bool,
}

static LISTED: LazyLock<Mutex<HashMap<PathBuf, Listed>>> = LazyLock::new(Mutex::default);

fn listed() -> MutexGuard<'static, HashMap<PathBuf, Listed>> {
  lock(&LISTED, "pending trigger sessions mutex")
}

/// List `session_dir`, which has just stored a pending trigger.
pub(crate) fn note_pending(session_dir: &Path) {
  let Some(root) = session_dir.parent() else { return };
  listed().entry(root.to_path_buf()).or_default().sessions.insert(session_dir.to_path_buf());
}

/// Add the session directories that a walk of `sessions_root` found holding a pending trigger.
pub fn add_walk(sessions_root: &Path, found: impl IntoIterator<Item = PathBuf>) {
  let mut listed = listed();
  let entry = listed.entry(sessions_root.to_path_buf()).or_default();
  entry.sessions.extend(found);
  entry.walked = true;
}

/// The session directories under `sessions_root` that can hold a pending trigger, or `None` before the first walk.
pub fn sessions(sessions_root: &Path) -> Option<Vec<PathBuf>> {
  listed()
    .get(sessions_root)
    .filter(|entry| entry.walked)
    .map(|entry| entry.sessions.iter().cloned().collect())
}
