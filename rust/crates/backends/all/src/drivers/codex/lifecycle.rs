//! The codex lifecycle: a resumed thread continues from its rollout file under the codex sessions directory, so the
//! conversation is held on this host while such a file exists.

use std::path::Path;
use std::sync::Arc;

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{BackendLifecycle, SideFork};

use crate::drivers::codex::host::{CodexHost, codex_home};
use crate::drivers::codex::{logins, rollout, side_fork};

/// The codex lifecycle over the homes that hold the rollout files.
pub struct CodexLifecycle {
  host: CodexHost,
}

impl CodexLifecycle {
  pub fn new(host: CodexHost) -> Self {
    Self { host }
  }

  /// Whether a rollout file of thread `native_id` exists under the sessions directory of `home`.
  pub fn holds(home: &Path, native_id: &str) -> anyhow::Result<bool> {
    let sessions_dir = home.join(rollout::CODEX_SESSIONS_DIR_NAME);
    if !sessions_dir.is_dir() {
      return Ok(false);
    }
    let rollouts = rollout::walk_files(&sessions_dir, |name| {
      rollout::rollout_thread_id(name).as_deref() == Some(native_id)
    })?;
    Ok(!rollouts.is_empty())
  }
}

impl BackendLifecycle for CodexLifecycle {
  fn side_fork(&self, _option: &BackendOption) -> anyhow::Result<Option<Arc<dyn SideFork>>> {
    Ok(Some(side_fork::side_fork(&self.host)))
  }

  fn holds_native_conversation(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    native_id: &str,
  ) -> anyhow::Result<bool> {
    Self::holds(&logins::option_login(cfg, option, &codex_home(&self.host))?.home, native_id)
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
    assert!(!CodexLifecycle::holds(home.path(), THREAD).unwrap());
    fs::write(day.join(format!("rollout-2026-12-01T10-00-00-{THREAD}.jsonl")), b"{}\n").unwrap();
    assert!(CodexLifecycle::holds(home.path(), THREAD).unwrap());
    assert!(!CodexLifecycle::holds(home.path(), "0190a1b2-c3d4-7e5f-8a9b-000000000000").unwrap());
  }

  #[test]
  fn a_missing_sessions_directory_holds_no_thread() {
    let home = tempfile::tempdir().unwrap();
    assert!(!CodexLifecycle::holds(home.path(), THREAD).unwrap());
  }
}
