//! The fact-checkpoint prewarm of a release switch. The release that a switch moves to runs it against the live home
//! while the old server still serves. The new server's boot then finds a checkpoint for each session and reads only the
//! tail past it, so its recovery does not read whole logs before the port opens.
//!
//! For each session whose live log has no checkpoint at the current format version, the prewarm runs the scan that a
//! boot's full read runs. That scan reads the log up to its length at its start, and writes the checkpoint the boot's
//! own scan would write. A session with a checkpoint already, or with no live log, is not scanned. Sessions go newest log
//! first, so a bounded prewarm covers the sessions a boot reads first. A session whose scan fails is logged and counted,
//! and the prewarm goes on to the next one. An interrupted prewarm keeps each checkpoint it finished. A boot scans every
//! session that has none, so an interrupted prewarm changes only the time the boot takes.
//!
//! The prewarm writes only files of the current version. It never touches a file that the old server writes, which
//! carries the legacy name or an older version.

use charliebot_core::logging::STORE_LOG_TARGET;

use crate::Store;
use crate::StoreResult;
use crate::event_types::FileIdentity;

/// What a prewarm did, counted by session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PrewarmCounts {
  /// Sessions whose checkpoint this prewarm wrote.
  pub built: usize,
  /// Sessions that already had a checkpoint at the current version.
  pub already_built: usize,
  /// Sessions whose log changed during the scan, so no checkpoint was written for them.
  pub skipped: usize,
  /// Sessions whose scan failed or whose checkpoint was not written. Each cause is logged.
  pub failed: usize,
}

impl Store {
  /// Build the current-version checkpoint of each session whose live log has none. `should_stop` is checked before each
  /// session, so a stop ends the prewarm after the session in progress. Only a failure to list the sessions is an error;
  /// a session's failure is logged and counted.
  pub fn prewarm_fact_checkpoints(
    &self,
    mut should_stop: impl FnMut() -> bool,
  ) -> StoreResult<PrewarmCounts> {
    let mut counts = PrewarmCounts::default();
    for session_id in self.live_logs_newest_first()? {
      if should_stop() {
        break;
      }
      if self.fact_checkpoint_path(&session_id).exists() {
        counts.already_built += 1;
        continue;
      }
      match self.scan_live_facts(&session_id) {
        Ok(Some(scanned)) if scanned.checkpoint_written => counts.built += 1,
        Ok(Some(_)) => counts.failed += 1,
        Ok(None) => counts.skipped += 1,
        Err(error) => {
          tracing::warn!(
            target: STORE_LOG_TARGET,
            session_id = %session_id,
            error = %error,
            "fact_checkpoint_prewarm_failed"
          );
          counts.failed += 1;
        }
      }
    }
    Ok(counts)
  }

  /// The sessions that have a live log, newest log first, with ties in session-id order.
  fn live_logs_newest_first(&self) -> StoreResult<Vec<String>> {
    let mut logs = Vec::new();
    for session_id in self.session_dir_names_on_disk()? {
      if let Some(identity) = FileIdentity::read(&self.chat_events_path(&session_id))? {
        logs.push((identity.mtime_ns, session_id));
      }
    }
    logs.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    Ok(logs.into_iter().map(|(_, session_id)| session_id).collect())
  }
}
