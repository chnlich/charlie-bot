//! The pending triggers of every session under a sessions directory, read strictly. A trigger file that cannot be read
//! or decoded fails the whole read, so a caller that keeps paths because a trigger names them never works from a
//! partial list.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_store::layout;
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};

/// Every pending trigger under `sessions_root` with the path of its file, one session directory at a time in name order.
/// A session without a trigger directory has none. A sessions directory that cannot be listed, or a trigger file that
/// does not read as a trigger record, is an error. This scan reads each listed file directly: the shared trigger-directory
/// memo skips a file that vanishes between listing and stat, but a guard must fail on that partial read.
pub fn pending_in_sessions(sessions_root: &Path) -> Result<Vec<(PathBuf, PendingTrigger)>> {
  let listing = || format!("reading sessions directory {}", sessions_root.display());
  let mut session_dirs = Vec::new();
  for entry in fs::read_dir(sessions_root).with_context(listing)? {
    let entry = entry.with_context(listing)?;
    let file_type = entry.file_type().with_context(listing)?;
    if file_type.is_dir() {
      session_dirs.push(entry.path());
    }
  }
  session_dirs.sort();
  let mut pending = Vec::new();
  for session_dir in session_dirs {
    let dir = layout::triggers_dir(&session_dir);
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => continue,
      Err(error) => return Err(error).with_context(|| format!("reading trigger directory {}", dir.display())),
    };
    let mut paths = Vec::new();
    for entry in entries {
      let entry = entry.with_context(|| format!("reading trigger directory {}", dir.display()))?;
      if entry.file_name().to_string_lossy().ends_with(".json") {
        paths.push(entry.path());
      }
    }
    paths.sort();
    for path in paths {
      let trigger = trigger_files::read_trigger(&path)?;
      if trigger.status == TriggerStatus::Pending {
        pending.push((path, trigger));
      }
    }
  }
  Ok(pending)
}
