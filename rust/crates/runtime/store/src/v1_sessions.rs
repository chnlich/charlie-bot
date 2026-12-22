//! Startup refusal for homes that still contain v1 session metadata.

use std::fs;
use std::io;
use std::io::ErrorKind;
use std::path::Path;

use serde_json::Value;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::parallel_walk;

use crate::metadata::MetadataReadError;
use crate::v1_session_conversion::{CONVERSION_SCRIPT, V1_SESSION_CONVERSION_GUIDANCE};

/// The count of session directories whose metadata has no non-null `profile` field. The directories are read in
/// parallel. The first unreadable one in directory order fails the count.
pub fn count_v1_sessions(sessions_dir: &Path) -> Result<usize, String> {
  if !sessions_dir.is_dir() {
    return Ok(0);
  }
  let entries = fs::read_dir(sessions_dir)
    .and_then(|entries| {
      entries.map(|entry| entry.map(|entry| entry.path())).collect::<io::Result<Vec<_>>>()
    })
    .map_err(|error| format!("{}: {error}", sessions_dir.display()))?;
  let mut count = 0;
  for is_v1 in parallel_walk::map(&entries, |session_dir| is_v1_session(session_dir)) {
    if is_v1? {
      count += 1;
    }
  }
  Ok(count)
}

/// Whether `session_dir` is a session directory whose metadata has no non-null `profile` field.
fn is_v1_session(session_dir: &Path) -> Result<bool, String> {
  let name = session_dir.file_name().expect("a directory entry names a file").to_string_lossy();
  if !session_dir.is_dir() || crate::task_tree::is_staging_name(&name) {
    return Ok(false);
  }
  let path = crate::layout::metadata_path(session_dir);
  let metadata = match crate::metadata::read_metadata_value(&path) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
    Err(error) => {
      return Err(match error {
        MetadataReadError::Io(error) => format!("{}: {error}", path.display()),
        MetadataReadError::Json(message) => {
          format!("{} is not valid JSON: {message}", path.display())
        }
      });
    }
  };
  let object =
    metadata.as_object().ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
  Ok(object.get("profile").is_none_or(Value::is_null))
}

/// The startup refusal when the home contains sessions that would disappear from v2 listings.
pub fn require_no_v1_sessions(cfg: &CharlieBotConfig) -> Result<(), String> {
  let count = count_v1_sessions(&cfg.sessions_dir())?;
  if count == 0 {
    return Ok(());
  }
  let home = &cfg.charliebot_home;
  let noun = if count == 1 { "session" } else { "sessions" };
  Err(format!(
    "{} holds {count} v1 {noun}: a v1 session's metadata.json has no profile, and the server lists only sessions with a profile. Stop every writer of the home; {V1_SESSION_CONVERSION_GUIDANCE}\nFor this home the two commands are:\n  uv run python {CONVERSION_SCRIPT} dry-run --home {}\n  uv run python {CONVERSION_SCRIPT} apply --home {}",
    home.display(),
    home.display(),
    home.display()
  ))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn counts_only_session_directories_without_profiles() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("sessions");
    fs::create_dir_all(sessions.join("old")).unwrap();
    fs::write(sessions.join("old/metadata.json"), r#"{"id":"old"}"#).unwrap();
    fs::create_dir_all(sessions.join("new")).unwrap();
    fs::write(sessions.join("new/metadata.json"), r#"{"profile":"manager"}"#).unwrap();
    fs::create_dir_all(sessions.join(".task-pending.tmp")).unwrap();
    fs::write(sessions.join(".task-pending.tmp/metadata.json"), "{}").unwrap();
    assert_eq!(count_v1_sessions(&sessions).unwrap(), 1);
  }

  #[test]
  fn startup_refusal_explains_how_to_restore_the_conversion_script() {
    let home = tempfile::tempdir().unwrap();
    let legacy = home.path().join("sessions/old");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("metadata.json"), r#"{"id":"old","name":"old"}"#).unwrap();
    let cfg = charliebot_core::config::load_config(
      home.path(),
      &charliebot_core::config::ConfigSchema::default(),
    )
    .unwrap();

    let error = require_no_v1_sessions(&cfg).unwrap_err();

    assert!(error.contains("holds 1 v1 session"), "{error}");
    assert!(error.contains("the conversion script was deleted"), "{error}");
    assert!(error.contains("scripts/v1_session_conversion.py"), "{error}");
    assert!(error.contains("git worktree add <dir> e2f27b133"), "{error}");
    assert!(error.contains("uv sync --frozen"), "{error}");
    assert!(error.contains("uv run python scripts/v1_session_conversion.py dry-run"), "{error}");
    assert!(error.contains("uv run python scripts/v1_session_conversion.py apply"), "{error}");
  }
}
