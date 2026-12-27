//! The trigger-file lists shared by the asynchronous manager API and blocking readers.

use std::cmp::Reverse;
use std::fs::Metadata;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_store::trigger_files::{self, PendingTrigger};

/// One session's trigger files, in newest-first creation order.
pub(crate) fn list(directory: &Path) -> anyhow::Result<Vec<PendingTrigger>> {
  read(directory, trigger_files::iter_trigger_record_stats(directory))
}

/// [`list`] without the `ended` directory, which gains a file for each trigger that ends: the cost stays with the live
/// waits. The result can still hold an ended record that is not moved yet, so the caller checks the status.
pub(crate) fn list_unended(directory: &Path) -> anyhow::Result<Vec<PendingTrigger>> {
  let start = Instant::now();
  let files = trigger_files::iter_trigger_file_stats(directory);
  let scan = start.elapsed();
  let file_count = files.as_ref().map(Vec::len).ok();
  let result = match files {
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    files => read(directory, files),
  };
  let total = start.elapsed();
  if total >= Duration::from_secs(1) {
    tracing::warn!(
      target: TRIGGERS_LOG_TARGET,
      path = %directory.display(),
      ?file_count,
      scan_ms = scan.as_millis(),
      read_and_sort_ms = (total - scan).as_millis(),
      "slow_unended_trigger_list"
    );
  }
  result
}

fn read(
  directory: &Path,
  files: io::Result<Vec<(PathBuf, Metadata)>>,
) -> anyhow::Result<Vec<PendingTrigger>> {
  let files = files.with_context(|| format!("read {}", directory.display()))?;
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
