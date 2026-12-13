//! The trigger-file list shared by the asynchronous manager API and blocking readers.

use std::cmp::Reverse;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_store::trigger_files::{self, PendingTrigger};

/// One session's trigger files, in newest-first creation order.
pub(crate) fn list(directory: &Path) -> anyhow::Result<Vec<PendingTrigger>> {
  match std::fs::metadata(directory) {
    Ok(_) => {}
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error).with_context(|| format!("stat {}", directory.display())),
  }
  let files = trigger_files::iter_trigger_file_stats(directory)?;
  let mut triggers = Vec::new();
  for (path, _stat) in files {
    match trigger_files::read_trigger(&path) {
      Ok(trigger) => triggers.push(trigger),
      Err(error) => {
        tracing::warn!(target: TRIGGERS_LOG_TARGET, path = %path.display(), error = %error, "trigger_load_failed")
      }
    }
  }
  triggers.sort_by_key(|trigger| Reverse(trigger.created_at));
  Ok(triggers)
}
