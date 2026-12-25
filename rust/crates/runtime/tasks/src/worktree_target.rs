//! The Rust build directory of a task worktree. A worker run compiles into `<worktree>/rust/target`, and that
//! directory is removed once no run of the worktree's session can still reuse it. While the task is open, a pending
//! trigger also keeps the directory for its wake; a trigger left behind by a closed task does not. Only the build
//! directory goes: the worktree's source, git metadata and uncommitted changes stay, so a continuation resumes in the
//! same tree.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use charliebot_core::event_types;
use charliebot_store::layout;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{self, RunRecord};
use charliebot_store::trigger_files::{self, TriggerStatus};
use serde_json::{Map, Value, json};

use crate::execution::TaskExecutionAdapter;
use crate::worker;

/// The build directory under a task worktree's root.
const TARGET_DIR: &str = "rust/target";

/// Delete `<worktree>/rust/target`. An absent directory is already gone. Symlinks at `rust` or `rust/target` are
/// refused, since they can redirect removal outside the worktree.
async fn remove_rust_target(worktree: &Path) -> anyhow::Result<()> {
  let rust = worktree.join("rust");
  let target = worktree.join(TARGET_DIR);
  let rust_metadata = match std::fs::symlink_metadata(&rust) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
    Err(error) => {
      return Err(anyhow::Error::from(error).context(format!("reading {}", rust.display())));
    }
  };
  if rust_metadata.file_type().is_symlink() {
    anyhow::bail!(
      "refusing to remove rust/target through the symlink {} (target: {})",
      rust.display(),
      target.display()
    );
  }
  let metadata = match std::fs::symlink_metadata(&target) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
    Err(error) => {
      return Err(anyhow::Error::from(error).context(format!("reading {}", target.display())));
    }
  };
  if metadata.file_type().is_symlink() {
    anyhow::bail!("refusing to remove the symlink {}", target.display());
  }
  let doomed = target.clone();
  tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&doomed))
    .await
    .context(format!("joining removal of {}", target.display()))?
    .with_context(|| format!("removing {}", target.display()))?;
  tracing::info!(target: "charliebot_tasks", path = %target.display(), "worktree_rust_target_removed");
  Ok(())
}

/// Whether the session directory holds a pending trigger. An unreadable trigger state is an error rather than no
/// trigger, since removal cannot tell whether a wake still needs the build.
fn session_has_pending_trigger(session_dir: &Path) -> anyhow::Result<bool> {
  let triggers = trigger_files::read_top_trigger_files(layout::triggers_dir(session_dir))?;
  Ok(triggers.into_iter().any(|trigger| trigger.status == TriggerStatus::Pending))
}

impl TaskExecutionAdapter {
  /// Remove the run's worktree `rust/target` once no other run of that worktree is running or queued. While the task
  /// is open, a pending trigger also keeps the directory; a trigger a closed task leaves behind does not. Every end of
  /// a worker run reaches this, whatever its outcome.
  ///
  /// The live-run check, the task-state and trigger reads, and the removal hold the control lock, which every run
  /// registration takes. A run registered before the check is live and keeps the target. A run registered after the
  /// removal compiles afresh.
  ///
  /// A failure is logged with its path and error, and written to the run's events log as an error event. The run's
  /// outcome is unchanged.
  pub async fn remove_idle_worktree_target(&self, session_id: &str, run: &RunRecord) {
    let Some(worktree_path) = run.worktree_path.as_deref() else { return };
    let result: anyhow::Result<()> = async {
      let _guard = self.features.store.control_lock().await;
      if self.worktree_has_live_run(session_id, run, worktree_path)? {
        return Ok(());
      }
      if self.features.store.task_state(session_id)? == "open"
        && session_has_pending_trigger(&self.features.store.session_dir(session_id))?
      {
        return Ok(());
      }
      remove_rust_target(Path::new(worktree_path)).await
    }
    .await;
    let Err(error) = result else { return };
    let message =
      format!("removing the worktree's rust/target failed for {worktree_path}: {error:#}");
    tracing::error!(
      target: "charliebot_tasks",
      session_id,
      run_id = %run.id,
      worktree = worktree_path,
      error = %error,
      "worktree_rust_target_remove_failed"
    );
    let event_path =
      self.features.store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
    let event = Map::from_iter([
      ("type".to_string(), json!(event_types::ERROR)),
      ("message".to_string(), json!(message)),
      ("content".to_string(), json!(message)),
      ("timestamp".to_string(), json!(UtcDateTime::now().to_isoformat_text())),
    ]);
    if let Err(write_error) = worker::append_run_event_to_path(&event_path, &Value::Object(event)) {
      tracing::error!(
        target: "charliebot_tasks",
        session_id,
        run_id = %run.id,
        error = %write_error,
        "worktree_rust_target_event_failed"
      );
    }
  }
}
