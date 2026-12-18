//! The codex lifecycle: a resumed thread continues from its rollout file under the codex sessions directory, so the
//! conversation is held on this host while such a file exists.

use std::path::PathBuf;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::backend::BackendLifecycle;

use crate::drivers::codex::rollout;

/// The codex lifecycle over the sessions directory that holds the rollout files.
pub struct CodexLifecycle {
  sessions_dir: PathBuf,
}

impl CodexLifecycle {
  pub fn new(sessions_dir: PathBuf) -> Self {
    Self { sessions_dir }
  }

  /// Whether a rollout file of thread `native_id` exists under the sessions directory.
  pub fn holds(&self, native_id: &str) -> anyhow::Result<bool> {
    if !self.sessions_dir.is_dir() {
      return Ok(false);
    }
    let rollouts = rollout::walk_files(&self.sessions_dir, |name| {
      rollout::rollout_thread_id(name).as_deref() == Some(native_id)
    })?;
    Ok(!rollouts.is_empty())
  }
}

impl BackendLifecycle for CodexLifecycle {
  fn holds_native_conversation(
    &self,
    _cfg: &CharlieBotConfig,
    native_id: &str,
  ) -> anyhow::Result<bool> {
    self.holds(native_id)
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;

  const THREAD: &str = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";

  #[test]
  fn a_thread_is_held_while_its_rollout_file_exists_under_the_sessions_directory() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("sessions");
    let day = sessions.join("2026").join("12").join("01");
    fs::create_dir_all(&day).unwrap();
    let lifecycle = CodexLifecycle::new(sessions);
    assert!(!lifecycle.holds(THREAD).unwrap());
    fs::write(day.join(format!("rollout-2026-12-01T10-00-00-{THREAD}.jsonl")), b"{}\n").unwrap();
    assert!(lifecycle.holds(THREAD).unwrap());
    assert!(!lifecycle.holds("0190a1b2-c3d4-7e5f-8a9b-000000000000").unwrap());
  }

  #[test]
  fn a_missing_sessions_directory_holds_no_thread() {
    let home = tempfile::tempdir().unwrap();
    assert!(!CodexLifecycle::new(home.path().join("sessions")).holds(THREAD).unwrap());
  }
}
