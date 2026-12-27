//! What the rebuilt context opens with, by the session's profile. Only manager sessions keep a memo.

use std::path::Path;

use charliebot_core::session_memo::SESSION_MEMO_NOTE;
use charliebot_store::layout;
use charliebot_store::metadata::{self, TaskProfile};

/// The session memo sentence for a manager session, nothing for a worker session. The session's profile decides, not
/// the memo file, so a manager whose memo is missing is still told to read it.
pub(super) fn lead(session_dir: &Path) -> Result<String, String> {
  let path = layout::metadata_path(session_dir);
  let meta = metadata::read_session_metadata(&path)
    .map_err(|error| format!("{}: {error}", path.display()))?
    .ok_or_else(|| format!("{}: no session metadata", path.display()))?;
  Ok(match meta.profile {
    TaskProfile::Manager => format!("{SESSION_MEMO_NOTE}\n"),
    TaskProfile::Worker => String::new(),
  })
}

#[cfg(test)]
mod tests {
  use charliebot_store::metadata::SessionMetadata;

  use super::*;

  /// The lead of a session with `profile`, read from a metadata file as the hook reads it.
  fn lead_of(profile: TaskProfile) -> String {
    let temp = tempfile::tempdir().unwrap();
    let meta = SessionMetadata::new("session-a", "synthetic", profile);
    std::fs::write(layout::metadata_path(temp.path()), meta.to_json_string(&[], false)).unwrap();
    lead(temp.path()).unwrap()
  }

  #[test]
  fn only_a_manager_sessions_rebuilt_context_opens_with_the_memo_sentence() {
    assert_eq!(lead_of(TaskProfile::Manager), format!("{SESSION_MEMO_NOTE}\n"));
    assert_eq!(lead_of(TaskProfile::Worker), "");
  }
}
