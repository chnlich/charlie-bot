//! The startup move of the ended trigger files that still lie at the top of a session's trigger directory: those a
//! release without the `ended` directory wrote, and those a killed server saved but did not move.

use std::io::ErrorKind;
use std::sync::Arc;

use anyhow::Context;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::{layout, trigger_files};

/// Moves the ended files of every session. It is a background disk read of the server start, so it takes its turn after
/// the first session list (`charliebot_services::startup_deferral`).
pub(crate) async fn move_after_first_list(features: Arc<FeatureContext>) -> anyhow::Result<()> {
  if !features.services.wait_deferred_reads().await {
    return Ok(());
  }
  let sessions_dir = features.store.config().sessions_dir();
  let stop = features.services.startup_stop.clone();
  tokio::task::spawn_blocking(move || {
    let entries = match std::fs::read_dir(&sessions_dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
      Err(error) => return Err(error).with_context(|| format!("read {}", sessions_dir.display())),
    };
    let mut moved = 0;
    for entry in entries {
      if stop.is_cancelled() {
        break;
      }
      let directory = layout::triggers_dir(&entry?.path());
      if !directory.is_dir() {
        continue;
      }
      match trigger_files::move_ended_triggers(&directory) {
        Ok(count) => moved += count,
        Err(error) => {
          tracing::warn!(target: TRIGGERS_LOG_TARGET, path = %directory.display(), error = %error, "{}", trigger_files::ENDED_MOVE_FAILED_EVENT)
        }
      }
    }
    tracing::info!(target: TRIGGERS_LOG_TARGET, moved, "ended_triggers_moved");
    Ok(())
  })
  .await
  .context("ended trigger move task failed")?
}
