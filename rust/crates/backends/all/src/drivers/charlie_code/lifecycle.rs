//! The charlie-code lifecycle: a resumed session continues from its transcript, `<id>.json` under the sessions directory
//! of its CLI home, so the conversation is held on this host while that transcript exists.

use std::path::PathBuf;

use charliebot_agents::cli_base::CliHost;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::home::{CHARLIE_CODE_HOME_DIR_NAME, CHARLIE_CODE_SESSIONS_DIR_NAME};
use charliebot_services::backend::BackendLifecycle;

/// The charlie-code sessions directory under the CLI home the host names.
pub fn sessions_dir(host: &CliHost) -> PathBuf {
  host.home.join(CHARLIE_CODE_HOME_DIR_NAME).join(CHARLIE_CODE_SESSIONS_DIR_NAME)
}

/// The charlie-code lifecycle over the sessions directory of its CLI home.
pub struct CharlieCodeLifecycle {
  sessions_dir: PathBuf,
}

impl CharlieCodeLifecycle {
  pub fn new(sessions_dir: PathBuf) -> Self {
    Self { sessions_dir }
  }

  /// Whether the transcript of session `native_id` exists under the sessions directory.
  pub fn holds(&self, native_id: &str) -> bool {
    self.sessions_dir.join(format!("{native_id}.json")).is_file()
  }
}

impl BackendLifecycle for CharlieCodeLifecycle {
  fn holds_native_conversation(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
    native_id: &str,
  ) -> anyhow::Result<bool> {
    Ok(self.holds(native_id))
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;

  #[test]
  fn a_session_is_held_while_its_transcript_exists_in_the_cli_home() {
    let home = tempfile::tempdir().unwrap();
    let host = CliHost { path: String::new(), home: home.path().to_path_buf() };
    let sessions = sessions_dir(&host);
    fs::create_dir_all(&sessions).unwrap();
    let lifecycle = CharlieCodeLifecycle::new(sessions.clone());
    assert!(!lifecycle.holds("abc"));
    fs::write(sessions.join("abc.json"), b"{}").unwrap();
    assert!(lifecycle.holds("abc"));
    assert!(!lifecycle.holds("abd"));
  }
}
