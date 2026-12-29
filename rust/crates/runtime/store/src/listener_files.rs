//! The listener files: one JSON file per chat place that a session listens to, under `$CHARLIEBOT_HOME/listeners/`.
//!
//! A file's name is the place's key (`<platform>/<place key>.json`), so one place names at most one session. The file
//! names the session that listens, the label the session shows for the place, and the read point of each thread: the
//! newest message id stored into the session. Every write takes the store's control guard, which proves the caller
//! holds the lock that also covers the arrival lookup and the store of a message.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use charliebot_core::fsutil;
use serde::{Deserialize, Serialize};

use crate::{ControlGuard, StoreError, StoreResult};

/// The directory under the profile home that holds the listener files, one subdirectory per platform.
pub const LISTENERS_DIR: &str = "listeners";

/// One listener file: the session that listens to a place, the place's label, and each thread's read point.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerFile {
  /// The session that listens to the place.
  pub session_id: String,
  /// The place's display name, such as `Slack #example-channel`.
  pub label: String,
  /// What the session has taken. A chat place maps a thread id to the newest message id stored into the session: a
  /// channel's top-level post keys its own thread by its id, and the key `""` is a channel's top-level floor, the newest
  /// top-level post it has stored. A pull request maps each item id the session received to the time it received it,
  /// and `conflict` to the head and base commits of the conflict it was told of.
  pub read_points: BTreeMap<String, String>,
}

/// The `listener` object of the attach response: the place a session listens to on a platform, and its label.
#[derive(Serialize)]
pub struct AttachedListener<'a> {
  /// The platform's name, such as `slack`.
  pub platform: &'a str,
  /// The place's key, which names its listener file.
  pub place: &'a str,
  /// The place's display name.
  pub label: &'a str,
}

/// One entry of a session's `listeners` overlay: a place the session listens to, with its label and scope. The platform
/// is the listener file's subdirectory name, so it is read, never stored.
#[derive(Serialize)]
pub struct ListenerOverlay<'a> {
  /// The platform the place is on: `slack`, `discord`, `feishu` or `github`.
  pub platform: &'a str,
  /// The place's key, which names its listener file.
  pub place: &'a str,
  /// The place's display name.
  pub label: &'a str,
  /// `thread` for one thread of a channel, `channel` for the whole channel, `pull_request` for a pull request.
  pub scope: &'a str,
}

impl ListenerFile {
  /// The attach response's view of this file's place on `platform`.
  pub fn attached<'a>(&'a self, platform: &'a str, place_key: &'a str) -> AttachedListener<'a> {
    AttachedListener { platform, place: place_key, label: &self.label }
  }

  /// The overlay of this file's place on `platform`, with the scope that the caller reads from the platform's key.
  pub fn overlay<'a>(
    &'a self,
    platform: &'a str,
    place_key: &'a str,
    scope: &'a str,
  ) -> ListenerOverlay<'a> {
    ListenerOverlay { platform, place: place_key, label: &self.label, scope }
  }
}

/// Refuse a place key that is not a plain file name. A place key is the address fields joined by `-`, and a platform's
/// message ids and post nonces are plain names too, so every key under `listeners/` shares this check.
pub fn check_plain_key(place_key: &str) -> StoreResult<()> {
  if place_key.is_empty()
    || !place_key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
  {
    return Err(StoreError::invalid(format!(
      "listener place key {place_key:?} is not a plain file name"
    )));
  }
  Ok(())
}

/// The file path of one place: `<home>/listeners/<platform>/<place_key>.json`.
pub fn listener_path(home: &Path, platform: &str, place_key: &str) -> StoreResult<PathBuf> {
  check_plain_key(place_key)?;
  Ok(home.join(LISTENERS_DIR).join(platform).join(format!("{place_key}.json")))
}

/// The listener file of one place, or None when no session listens to it.
pub fn read_listener(
  home: &Path,
  platform: &str,
  place_key: &str,
) -> StoreResult<Option<ListenerFile>> {
  let path = listener_path(home, platform, place_key)?;
  let read = fsutil::read_json_replaced(&path, |text| {
    serde_json::from_str(text).map_err(|error| {
      StoreError::new(format!("listener file {} does not parse: {error}", path.display()))
    })
  });
  match read {
    Ok(listener) => Ok(Some(listener)),
    Err(_) if !path.exists() => Ok(None),
    Err(error) => Err(error),
  }
}

/// Write one place's listener file, replacing the previous one.
pub fn write_listener(
  home: &Path,
  platform: &str,
  place_key: &str,
  file: &ListenerFile,
  _guard: &ControlGuard,
) -> StoreResult<()> {
  let path = listener_path(home, platform, place_key)?;
  fs::create_dir_all(path.parent().expect("a listener path has a platform directory"))?;
  let text = serde_json::to_string_pretty(file)?;
  fsutil::atomic_write_text(&path, &format!("{text}\n"))?;
  Ok(())
}

/// Remove one place's listener file. Returns false when the place had none.
pub fn remove_listener(
  home: &Path,
  platform: &str,
  place_key: &str,
  _guard: &ControlGuard,
) -> StoreResult<bool> {
  let path = listener_path(home, platform, place_key)?;
  match fs::remove_file(&path) {
    Ok(()) => Ok(true),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
    Err(error) => Err(error.into()),
  }
}

/// The place key of every listener file of a platform, in name order, without reading the files. A platform with no
/// directory has none.
pub fn listener_keys(home: &Path, platform: &str) -> StoreResult<Vec<String>> {
  let dir = home.join(LISTENERS_DIR).join(platform);
  let entries = match fs::read_dir(&dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error.into()),
  };
  let mut keys = Vec::new();
  for entry in entries {
    let name = entry?.file_name().to_string_lossy().into_owned();
    if let Some(key) = name.strip_suffix(".json") {
      keys.push(key.to_string());
    }
  }
  keys.sort();
  Ok(keys)
}

/// Every listener file of a platform, by place key in name order. A platform with no directory has none. The reads take
/// no control guard, so a file that a detach removes after the listing is left out.
pub fn list_listeners(home: &Path, platform: &str) -> StoreResult<Vec<(String, ListenerFile)>> {
  let mut listeners = Vec::new();
  for key in listener_keys(home, platform)? {
    if let Some(file) = read_listener(home, platform, &key)? {
      listeners.push((key, file));
    }
  }
  Ok(listeners)
}

/// Every place a session listens to on a platform, by place key in name order, found by reading every listener file of
/// the platform.
pub fn listeners_of_session(
  home: &Path,
  platform: &str,
  session_id: &str,
) -> StoreResult<Vec<(String, ListenerFile)>> {
  let mut places = list_listeners(home, platform)?;
  places.retain(|(_, file)| file.session_id == session_id);
  Ok(places)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample(session: &str) -> ListenerFile {
    ListenerFile {
      session_id: session.to_string(),
      label: "Slack #alerts".to_string(),
      read_points: BTreeMap::from([(
        "1700000000.000100".to_string(),
        "1700000000.000200".to_string(),
      )]),
    }
  }

  #[tokio::test]
  async fn listener_file_round_trips_and_lists_by_place_key() {
    let home = tempfile::tempdir().expect("a scratch home");
    let lock = crate::control::ControlLock::new(uuid::Uuid::nil(), Default::default());
    let guard = lock.lock().await;
    write_listener(home.path(), "slack", "T1-C2-1700000000.000100", &sample("s-a"), &guard)
      .expect("writes");
    write_listener(home.path(), "slack", "T1-C2", &sample("s-b"), &guard).expect("writes");
    let read = read_listener(home.path(), "slack", "T1-C2").expect("reads").expect("present");
    assert_eq!(read, sample("s-b"));
    assert_eq!(
      serde_json::json!(read.attached("slack", "T1-C2")),
      serde_json::json!({"platform": "slack", "place": "T1-C2", "label": "Slack #alerts"}),
    );
    assert_eq!(
      serde_json::json!(read.overlay("slack", "T1-C2", "channel")),
      serde_json::json!({"platform": "slack", "place": "T1-C2", "label": "Slack #alerts", "scope": "channel"}),
    );
    let keys: Vec<String> =
      list_listeners(home.path(), "slack").expect("lists").into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, vec!["T1-C2".to_string(), "T1-C2-1700000000.000100".to_string()]);
    // The name-only listing reads no file: a file that does not parse still shows by its key, and a file that is not a
    // listener file shows at all.
    let dir = home.path().join(LISTENERS_DIR).join("slack");
    fs::write(dir.join("T1-C9.json"), "not json").expect("writes a corrupt listener file");
    fs::write(dir.join("notes.txt"), "stray").expect("writes a stray file");
    assert_eq!(
      listener_keys(home.path(), "slack").expect("lists names"),
      vec!["T1-C2".to_string(), "T1-C2-1700000000.000100".to_string(), "T1-C9".to_string()],
    );
    fs::remove_file(dir.join("T1-C9.json")).expect("removes the corrupt file");
    write_listener(home.path(), "slack", "T1-C3", &sample("s-a"), &guard).expect("writes");
    let held = listeners_of_session(home.path(), "slack", "s-a").expect("scans");
    let held: Vec<&str> = held.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(held, vec!["T1-C2-1700000000.000100", "T1-C3"]);
    assert!(remove_listener(home.path(), "slack", "T1-C2", &guard).expect("removes"));
    assert!(!remove_listener(home.path(), "slack", "T1-C2", &guard).expect("removes nothing"));
  }

  #[test]
  fn a_listener_file_gone_after_the_listing_is_left_out() {
    let home = tempfile::tempdir().expect("a scratch home");
    let dir = home.path().join(LISTENERS_DIR).join("slack");
    fs::create_dir_all(&dir).expect("creates the platform directory");
    // A dangling link lists by its name and reads as absent, as a file that a detach removes after the listing does.
    std::os::unix::fs::symlink(home.path().join("gone"), dir.join("T1-C3.json")).expect("links");
    assert_eq!(
      listener_keys(home.path(), "slack").expect("lists names"),
      vec!["T1-C3".to_string()]
    );
    assert!(list_listeners(home.path(), "slack").expect("lists").is_empty());
  }

  #[test]
  fn a_place_key_that_is_not_a_plain_file_name_is_refused() {
    let home = Path::new("/nonexistent-home");
    assert!(listener_path(home, "slack", "../escape").is_err());
    assert!(listener_path(home, "slack", "").is_err());
  }
}
