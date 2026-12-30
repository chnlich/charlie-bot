//! The Rust build directory of a task worktree. A worker run compiles into `<worktree>/rust/target`, and that
//! directory is removed once no run of the worktree's session can still reuse it. While the task is open, a pending
//! trigger also keeps the directory for its wake; a trigger left behind by a closed task does not. Only the build
//! directory goes: the worktree's source, git metadata and uncommitted changes stay, so a continuation resumes in the
//! same tree.
//!
//! A build directory can hold many gigabytes, so the control lock covers only its move into a `rust/.removed-target-*`
//! directory, which git ignores. It is deleted once the lock is free. A directory that a dead server left there goes
//! with the worktree's next removal.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::event_types;
use charliebot_store::layout;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{self, RunRecord};
use charliebot_store::trigger_files::{self, TriggerStatus};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::execution::TaskExecutionAdapter;
use crate::worker;

/// The build directory under a task worktree's root.
const TARGET_DIR: &str = "rust/target";

/// The name prefix, under `rust/`, of a directory that holds a moved build directory.
const REMOVED_PREFIX: &str = ".removed-target-";

/// Move `<worktree>/rust/target` aside by one rename, and return every directory under `rust/` that holds a moved build
/// directory. An absent directory is already gone. Symlinks at `rust` or `rust/target` are refused, since they can
/// redirect removal outside the worktree.
fn move_rust_target_aside(worktree: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let rust = worktree.join("rust");
  let target = worktree.join(TARGET_DIR);
  let is_symlink = |path: &Path| match std::fs::symlink_metadata(path) {
    Ok(metadata) => Ok(Some(metadata.file_type().is_symlink())),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(anyhow::Error::from(error).context(format!("reading {}", path.display()))),
  };
  let Some(rust_is_symlink) = is_symlink(&rust)? else { return Ok(Vec::new()) };
  if rust_is_symlink {
    anyhow::bail!(
      "refusing to remove rust/target through the symlink {} (target: {})",
      rust.display(),
      target.display()
    );
  }
  match is_symlink(&target)? {
    Some(true) => anyhow::bail!("refusing to remove the symlink {}", target.display()),
    Some(false) => {
      let holder = rust.join(format!("{REMOVED_PREFIX}{}", Uuid::new_v4().simple()));
      std::fs::create_dir(&holder).context(format!("creating {}", holder.display()))?;
      std::fs::write(holder.join(".gitignore"), "*\n")
        .context(format!("writing the ignore file of {}", holder.display()))?;
      std::fs::rename(&target, holder.join("target"))
        .context(format!("moving {} aside", target.display()))?;
    }
    None => {}
  }
  let mut moved = Vec::new();
  for entry in std::fs::read_dir(&rust).context(format!("listing {}", rust.display()))? {
    let entry = entry.context(format!("listing {}", rust.display()))?;
    let name = entry.file_name();
    let Some(id) = name.to_str().and_then(|name| name.strip_prefix(REMOVED_PREFIX)) else {
      continue;
    };
    if id.len() == 32 && Uuid::parse_str(id).is_ok() && entry.file_type()?.is_dir() {
      moved.push(entry.path());
    }
  }
  Ok(moved)
}

/// The worktree whose deletion waits, the channel that says it started and the channel that lets it go on.
#[cfg(test)]
type Pause = (PathBuf, std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
#[cfg(test)]
static PAUSE: std::sync::Mutex<Option<Pause>> = std::sync::Mutex::new(None);

/// Holds the deletion of the paused worktree's directories, for a test.
#[cfg(test)]
fn pause_deletion(moved: &[PathBuf]) {
  let paused = PAUSE
    .lock()
    .unwrap()
    .take_if(|(worktree, ..)| moved.iter().any(|path| path.starts_with(&*worktree)));
  if let Some((_, started, resume)) = paused {
    started.send(()).unwrap();
    resume.recv().unwrap();
  }
}

/// Delete the directories that [`move_rust_target_aside`] returned. One deletion runs at a time, so two ends of one
/// worktree's runs do not delete the same directory together.
fn delete_moved(moved: &[PathBuf]) -> anyhow::Result<()> {
  static DELETING: std::sync::Mutex<()> = std::sync::Mutex::new(());
  let _deleting = DELETING.lock().expect("build directory deletion mutex is not poisoned");
  #[cfg(test)]
  pause_deletion(moved);
  for holder in moved {
    if !holder.symlink_metadata().is_ok_and(|meta| meta.is_dir())
      || std::fs::read(holder.join(".gitignore")).as_deref().ok() != Some(b"*\n")
    {
      continue;
    }
    // The ignore file goes last, so git never sees a half-deleted build.
    for (path, remove) in [
      (holder.join("target"), std::fs::remove_dir_all as fn(PathBuf) -> std::io::Result<()>),
      (holder.join(".gitignore"), std::fs::remove_file),
      (holder.clone(), std::fs::remove_dir),
    ] {
      match remove(path.clone()) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
          return Err(anyhow::Error::from(error).context(format!("removing {}", path.display())));
        }
      }
    }
    tracing::info!(target: "charliebot_tasks", path = %holder.display(), "worktree_rust_target_removed");
  }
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
  /// The live-run check, the task-state and trigger reads, and the move aside hold the control lock, which every run
  /// registration takes. A run registered before the check is live and keeps the target. A run registered after the
  /// move compiles afresh.
  ///
  /// A failure is logged with its path and error, and written to the run's events log as an error event. The run's
  /// outcome is unchanged.
  pub async fn remove_idle_worktree_target(&self, session_id: &str, run: &RunRecord) {
    let Some(worktree_path) = run.worktree_path.as_deref() else { return };
    let result: anyhow::Result<()> = async {
      let moved = {
        let _guard = self.features.store.control_lock_with_facts(&[session_id]).await?;
        if self.worktree_has_live_run(session_id, run, worktree_path)? {
          return Ok(());
        }
        if self.features.store.task_state(session_id)? == "open"
          && session_has_pending_trigger(&self.features.store.session_dir(session_id))?
        {
          return Ok(());
        }
        move_rust_target_aside(Path::new(worktree_path))?
      };
      tokio::task::spawn_blocking(move || delete_moved(&moved))
        .await
        .context("joining the removal of a build directory")?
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

#[cfg(test)]
mod tests {
  use std::sync::mpsc;
  use std::time::Duration;

  use super::*;
  use crate::test_fixtures;

  /// While a build directory is deleted the control lock is free, and the target is already gone from the worktree. The
  /// removal also takes a directory that an earlier server left behind.
  #[tokio::test(flavor = "multi_thread")]
  async fn the_control_lock_is_free_while_a_build_directory_is_deleted() {
    let home = tempfile::tempdir().unwrap();
    let login = home.path().join("login");
    test_fixtures::write_login(&login);
    let tasks = test_fixtures::claude_tasks(
      &home.path().join("home"),
      &test_fixtures::claude_config(Some(login.as_path())),
    );
    let meta = test_fixtures::manager_session(
      &tasks.features,
      "target-removal",
      "fable",
      None,
      "claude-target",
    )
    .await;
    let worktree = home.path().join("worktree");
    let unrelated = worktree.join("rust/.removed-target-backup/target");
    std::fs::create_dir_all(&unrelated).unwrap();
    let left = worktree.join("rust").join(format!("{REMOVED_PREFIX}{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(worktree.join(TARGET_DIR)).unwrap();
    std::fs::create_dir_all(left.join("target")).unwrap();
    std::fs::write(left.join(".gitignore"), "*\n").unwrap();
    let run = RunRecord {
      worktree_path: Some(worktree.to_string_lossy().into_owned()),
      ..test_fixtures::run_record(
        &meta.id,
        "run-target",
        charliebot_store::run_records::RunKind::Work,
      )
    };
    let (started_tx, started) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel();
    *PAUSE.lock().unwrap() = Some((worktree.clone(), started_tx, resume_rx));

    let adapter = std::sync::Arc::clone(&tasks.adapter);
    let session_id = meta.id.clone();
    let removal =
      tokio::spawn(async move { adapter.remove_idle_worktree_target(&session_id, &run).await });
    tokio::task::spawn_blocking(move || started.recv().unwrap()).await.unwrap();
    let send = tasks.features.store.control_lock_for_user();
    // The deletion is held until `resume`, so a lock it kept would never arrive; the timeout only ends that hang.
    drop(tokio::time::timeout(Duration::from_secs(60), send).await.expect("the lock is free"));
    assert!(!worktree.join(TARGET_DIR).exists());
    resume.send(()).unwrap();
    removal.await.unwrap();

    assert!(unrelated.exists());
    assert_eq!(std::fs::read_dir(worktree.join("rust")).unwrap().count(), 1);
  }
}
