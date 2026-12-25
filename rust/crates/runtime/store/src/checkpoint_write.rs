//! Writing the fact checkpoint that a scan leaves. A scan builds its checkpoint from its fold ([`CheckpointFile`]) and
//! hands the result to [`Store::leave_checkpoint`], which writes it at the current version's file name.
//!
//! A checkpoint that cannot be built is not written, and a scan of that session fails to build one again on every
//! read. Its reason is logged once per session, so a session that keeps failing does not log on each scan.

use std::sync::atomic::Ordering;

use charliebot_core::logging::STORE_LOG_TARGET;

use crate::Store;
use crate::StoreResult;
use crate::fact_checkpoint::CheckpointFile;

impl Store {
  /// Make every later scan of this store write no checkpoint, for a reader that must change nothing in the home.
  pub fn stop_checkpoint_writes(&self) {
    self.checkpoint_writes_stopped.store(true, Ordering::Release);
  }

  /// Write the checkpoint a scan left, and report whether it was written. A checkpoint that cannot be built, or a write
  /// that fails, is logged with its reason rather than failing the scan. The file makes the next cold facts read
  /// faster. Its absence costs that read a full scan and nothing else.
  pub(crate) fn leave_checkpoint(
    &self,
    session_id: &str,
    checkpoint: StoreResult<CheckpointFile>,
  ) -> bool {
    if self.checkpoint_writes_stopped.load(Ordering::Acquire) {
      return true;
    }
    let checkpoint = match checkpoint {
      Ok(checkpoint) => checkpoint,
      Err(error) => {
        if self.unbuilt_checkpoints.first_failure(session_id) {
          tracing::warn!(target: STORE_LOG_TARGET, session_id, error = %error, "fact_checkpoint_not_written");
        }
        return false;
      }
    };
    let path = self.fact_checkpoint_path(session_id);
    let written = checkpoint.write(&path);
    if let Err(error) = &written {
      tracing::warn!(
        target: STORE_LOG_TARGET,
        session_id,
        path = %path.display(),
        error = %error,
        "fact_checkpoint_write_failed"
      );
    }
    written.is_ok()
  }
}
