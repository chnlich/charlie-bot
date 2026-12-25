//! The line a completed task's report carries about uncommitted work: the patch that the worktree removal saves, or the
//! working copy it keeps.
//!
//! The close writes the report before the removal runs (`execution::cleanup_worktree_if_delivered`), so the line is
//! read from a preview of that removal and goes into the same report.

use std::path::{Path, PathBuf};

use charliebot_services::FeatureContext;
use charliebot_store::metadata::SessionMetadata;

use crate::git::worktree_archive::preview_worktree_archive;

/// `summary` with one line for each working copy of `run_ids` whose removal saves a patch or keeps the copy. A task
/// with no parent reports to nobody, and `keep_worktree` removes nothing. Nothing here fails a close: a run that cannot
/// be read is logged and gets no line.
pub(crate) async fn with_unsaved_work(
  features: &FeatureContext,
  meta: &SessionMetadata,
  run_ids: &[String],
  summary: String,
) -> String {
  if meta.task_parent_id.is_none() || meta.task.as_ref().is_some_and(|task| task.keep_worktree) {
    return summary;
  }
  // Runs of one task may share a working copy; the newest of them is the one whose removal archives it.
  let mut copies: Vec<(PathBuf, &str)> = Vec::new();
  for run_id in run_ids {
    let run = match features.store.read_run_sync(&meta.id, run_id) {
      Ok(run) => run,
      Err(error) => {
        tracing::warn!(target: "charliebot_tasks", session_id = %meta.id, run_id, error = %error, "unsaved_work_run_unread");
        continue;
      }
    };
    let Some(run) = run.filter(|run| run.repo_path.is_some()) else { continue };
    let Some(path) = run.worktree_path.map(PathBuf::from) else { continue };
    if !path.is_dir() || path.is_symlink() {
      continue;
    }
    copies.retain(|(known, _)| *known != path);
    copies.push((path, run_id));
  }
  let mut lines = Vec::new();
  for (path, run_id) in copies {
    let run_dir = features.store.run_dir(&meta.id, run_id);
    match preview_worktree_archive(&path, &run_dir, run_id).await {
      Ok(Some(patch)) => lines.push(saved_line(features, &patch)),
      Ok(None) => {}
      Err(error) => lines.push(kept_line(&path, &error)),
    }
  }
  if lines.is_empty() { summary } else { format!("{summary}\n\n{}", lines.join("\n")) }
}

fn saved_line(features: &FeatureContext, patch: &Path) -> String {
  let days = match features.config.get() {
    Ok(config) => features.hooks.run_files_retention_days(&config),
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", error = %error, "unsaved_work_config_unread");
      None
    }
  };
  let expiry =
    days.map(|days| format!(" (goes {days} days after this session closes)")).unwrap_or_default();
  format!("Uncommitted changes saved as a patch: {}{expiry}", patch.display())
}

fn kept_line(path: &Path, error: &anyhow::Error) -> String {
  let reason = format!("{error:#}").split_whitespace().collect::<Vec<_>>().join(" ");
  format!("Working copy kept, not removed: {} ({reason})", path.display())
}
