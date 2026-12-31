//! The fact-checkpoint files that superseded versions left. A release reads only the file its own format version wrote
//! ([`crate::layout::fact_checkpoint_file_name`]), so the legacy name and each older version's file are dead once this
//! release serves. The server removes them after the first session list, which is after a switch has stopped the server that
//! wrote them.
//!
//! A file of a newer version stays. A release that a switch moves back to reads its own files and leaves a newer
//! release's files alone.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, Builder};
use std::time::Duration;

use charliebot_core::fsutil;
use charliebot_core::io_ledger;
use charliebot_core::logging::STORE_LOG_TARGET;

use crate::layout;
use crate::{Store, StoreResult};

/// The pause after each file the cleanup removes. A removal logs file system metadata, and a burst of removals
/// fills the journal that every write on the host needs.
const REMOVAL_PAUSE: Duration = Duration::from_millis(20);

/// Start the thread that removes the superseded checkpoint files of `store`'s sessions. It runs once.
pub fn spawn_remove_superseded(store: Arc<Store>) -> std::io::Result<()> {
  Builder::new().name("checkpoint-versions".to_string()).spawn(move || {
    match io_ledger::measured("checkpoint_versions", || {
      store.remove_superseded_fact_checkpoints(|| thread::sleep(REMOVAL_PAUSE))
    }) {
      Ok(removed) => tracing::info!(target: STORE_LOG_TARGET, removed, "superseded_fact_checkpoints_removed"),
      Err(error) => {
        tracing::error!(target: STORE_LOG_TARGET, error = %error, "superseded_fact_checkpoint_cleanup_failed")
      }
    }
  })?;
  Ok(())
}

impl Store {
  /// Remove the superseded checkpoint files, with their temporary siblings, from each session's data directory. A session
  /// that fails is logged, and the walk goes on with the next one. `pause` runs after each file removed. Returns the
  /// number of files removed.
  pub(crate) fn remove_superseded_fact_checkpoints(
    &self,
    mut pause: impl FnMut(),
  ) -> StoreResult<usize> {
    let mut removed = 0;
    for session_id in self.session_dir_names_on_disk()? {
      let data = layout::data_dir(&self.session_dir(&session_id));
      match remove_superseded_in(&data, &mut pause) {
        Ok(count) => removed += count,
        Err(error) => tracing::error!(
          target: STORE_LOG_TARGET,
          session_id = %session_id,
          error = %error,
          "superseded_fact_checkpoint_remove_failed"
        ),
      }
    }
    Ok(removed)
  }
}

/// Remove the superseded files in one data directory. A directory that does not exist holds none.
fn remove_superseded_in(data: &Path, pause: &mut impl FnMut()) -> StoreResult<usize> {
  let entries = match std::fs::read_dir(data) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
    Err(error) => return Err(crate::path_error(data, error)),
  };
  let mut removed = 0;
  for entry in entries {
    let entry = entry.map_err(|error| crate::path_error(data, error))?;
    if !entry.file_name().to_str().is_some_and(is_superseded) {
      continue;
    }
    let path = entry.path();
    match std::fs::remove_file(&path) {
      Ok(()) => {
        removed += 1;
        pause();
      }
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(crate::path_error(&path, error)),
    }
  }
  Ok(removed)
}

/// Whether a data-directory entry is a superseded fact checkpoint, or the temporary sibling that the atomic write of
/// one left.
fn is_superseded(entry: &str) -> bool {
  let owner = fsutil::sibling_target_name(entry).unwrap_or(entry);
  owner == layout::LEGACY_FACT_CHECKPOINT_FILE_NAME
    || layout::fact_checkpoint_version_of(owner)
      .is_some_and(|version| version < layout::FACT_CHECKPOINT_VERSION)
}
