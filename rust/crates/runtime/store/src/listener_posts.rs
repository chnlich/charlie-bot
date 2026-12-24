//! The posts a listening session made on a chat platform, one file per post under `$CHARLIEBOT_HOME/listeners/<platform>/
//! posted/`. A file's name is the post's key and its content names the session that posted it.
//!
//! A listener reads these records to tell its session's own posts from the rest. The key is the platform's message id
//! once the post is accepted, and, where the platform echoes a nonce the post was sent with on its live event (Discord),
//! the nonce, which is recorded before the post is sent. The pre-post record is the one a live echo finds, so the echo
//! never arrives before its mark. Every write takes the store's control guard, as the listener files do.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_core::fsutil;
use serde::{Deserialize, Serialize};

use crate::listener_files::{LISTENERS_DIR, check_plain_key};
use crate::{ControlGuard, StoreError, StoreResult};

/// The directory under a platform's listener directory that holds the post records.
pub const POSTED_DIR: &str = "posted";

/// One post record: the session that posted the message or the nonce.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PostRecord {
  session_id: String,
}

/// The file path of one post record: `<home>/listeners/<platform>/posted/<key>.json`.
fn posted_path(home: &Path, platform: &str, key: &str) -> StoreResult<PathBuf> {
  check_plain_key(key)?;
  Ok(home.join(LISTENERS_DIR).join(platform).join(POSTED_DIR).join(format!("{key}.json")))
}

/// Record that `session_id` posted the message or nonce `key` on `platform`, replacing any earlier record of that key.
pub fn record_post(
  home: &Path,
  platform: &str,
  key: &str,
  session_id: &str,
  _guard: &ControlGuard,
) -> StoreResult<()> {
  let path = posted_path(home, platform, key)?;
  fs::create_dir_all(path.parent().expect("a post record has a posted directory"))?;
  let text = serde_json::to_string(&PostRecord { session_id: session_id.to_string() })?;
  fsutil::atomic_write_text(&path, &format!("{text}\n"))?;
  Ok(())
}

/// The session that posted the message or nonce `key` on `platform`, or None when no post record names it.
pub fn posted_by(home: &Path, platform: &str, key: &str) -> StoreResult<Option<String>> {
  let path = posted_path(home, platform, key)?;
  match fs::read_to_string(&path) {
    Ok(text) => {
      let record: PostRecord = serde_json::from_str(&text).map_err(|error| {
        StoreError::new(format!("post record {} does not parse: {error}", path.display()))
      })?;
      Ok(Some(record.session_id))
    }
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error.into()),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn a_post_record_names_its_session_and_a_missing_one_names_none() {
    let home = tempfile::tempdir().expect("a scratch home");
    let lock = crate::control::ControlLock::new(uuid::Uuid::nil(), Default::default());
    let guard = lock.lock().await;
    record_post(home.path(), "discord", "900000000000000100", "s-poster", &guard).expect("records");
    assert_eq!(
      posted_by(home.path(), "discord", "900000000000000100").unwrap().as_deref(),
      Some("s-poster")
    );
    assert_eq!(posted_by(home.path(), "discord", "900000000000000101").unwrap(), None);
  }

  #[test]
  fn a_key_that_is_not_a_plain_file_name_is_refused() {
    let home = Path::new("/nonexistent-home");
    assert!(posted_by(home, "discord", "../escape").is_err());
  }
}
