//! The checkpoint refresh that runs while the server runs.
//!
//! A boot folds each session's tail past its checkpoint and leaves the checkpoint as it is, so a boot never copies the
//! event index. A session that takes appends and no cold read would carry its tail to the next boot. This sweep
//! rewrites the checkpoint of each session whose tail reaches [`REFRESH_TAIL_BYTES`], on a timer. For each session it
//! reads the checkpoint's header line and the log's length. It reads the log only for a session whose tail is due.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, Builder};
use std::time::Duration;

use charliebot_core::logging::STORE_LOG_TARGET;
use serde_json::Value;

use crate::checkpoint_extend::REFRESH_TAIL_BYTES;
use crate::event_types::FileIdentity;
use crate::{Store, StoreResult};

/// The time between two sweeps. The first sweep runs one interval after the server starts, so a boot never waits.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(300);

/// Start the thread that refreshes the due checkpoints of `store` once per [`REFRESH_INTERVAL`].
pub fn spawn(store: Arc<Store>) -> std::io::Result<()> {
  Builder::new().name("checkpoint-refresh".to_string()).spawn(move || {
    loop {
      thread::sleep(REFRESH_INTERVAL);
      if let Err(error) = store.refresh_due_checkpoints(REFRESH_TAIL_BYTES) {
        tracing::error!(target: STORE_LOG_TARGET, error = %error, "checkpoint_refresh_sweep_failed");
      }
    }
  })?;
  Ok(())
}

impl Store {
  /// Rewrite the checkpoint of each session whose appended tail is at least `refresh_tail_bytes`. A session without a
  /// checkpoint, or whose checkpoint names no offset, is left to its next cold read. A session that fails is logged,
  /// and the sweep goes on with the next one.
  pub(crate) fn refresh_due_checkpoints(&self, refresh_tail_bytes: u64) -> StoreResult<()> {
    for session_id in self.session_dir_names_on_disk()? {
      if let Err(error) = self.refresh_session_if_due(&session_id, refresh_tail_bytes) {
        tracing::error!(
          target: STORE_LOG_TARGET,
          session_id = %session_id,
          error = %error,
          "checkpoint_refresh_failed"
        );
      }
    }
    Ok(())
  }

  /// The names of the session directories under the sessions root. A root that does not exist holds none. The refresh
  /// sweep, the prewarm and the superseded-file cleanup walk sessions through this one listing.
  pub(crate) fn session_dir_names_on_disk(&self) -> StoreResult<Vec<String>> {
    let dir = self.config().sessions_dir();
    let entries = match std::fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
      Err(error) => return Err(crate::path_error(&dir, error)),
    };
    let mut names = Vec::new();
    for entry in entries {
      let entry = entry.map_err(|error| crate::path_error(&dir, error))?;
      let file_type = entry.file_type().map_err(|error| crate::path_error(&entry.path(), error))?;
      if file_type.is_dir() {
        names.push(entry.file_name().to_string_lossy().into_owned());
      }
    }
    Ok(names)
  }

  /// Fold one session's due tail into its checkpoint. The log is read only when its tail is due.
  fn refresh_session_if_due(&self, session_id: &str, refresh_tail_bytes: u64) -> StoreResult<()> {
    let path = self.chat_events_path(session_id);
    let Some(identity) = FileIdentity::read(&path)? else { return Ok(()) };
    let Some(offset) = checkpoint_offset(&self.fact_checkpoint_path(session_id))? else {
      return Ok(());
    };
    let Some(tail_bytes) = identity.size().checked_sub(offset) else { return Ok(()) };
    if tail_bytes < refresh_tail_bytes {
      return Ok(());
    }
    let archived = self.read_archive_offset(session_id)?;
    let archive_marks = self.archive_marks(session_id)?;
    self.scan_from_checkpoint(
      session_id,
      &path,
      identity,
      archived,
      archive_marks,
      Some(refresh_tail_bytes),
    )?;
    Ok(())
  }
}

/// The live-log offset that a checkpoint file's header names, read from its first line alone. `None` when the file is
/// absent or its header names no offset. Such a file is left to the next cold read, which validates it in full.
fn checkpoint_offset(path: &Path) -> StoreResult<Option<u64>> {
  let file = match File::open(path) {
    Ok(file) => file,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(crate::path_error(path, error)),
  };
  let mut header = Vec::new();
  BufReader::new(file)
    .read_until(b'\n', &mut header)
    .map_err(|error| crate::path_error(path, error))?;
  Ok(
    serde_json::from_slice::<Value>(&header).ok().and_then(|header| header.get("offset")?.as_u64()),
  )
}
