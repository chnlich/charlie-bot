//! The quota panel's readings on disk, in `state/quota_readings.json`: one JSON object of panel entries, keyed
//! `<provider>:<label>`. Only the server's poll loop writes it.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, ensure};
use charliebot_core::fsutil;
use charliebot_services::usage::{PANEL_FETCHED_AT, PANEL_PROVIDER, PANEL_WINDOWS};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Map, Value};

/// An empty file of readings records that the first request may have started, even if it never
/// returned a sample. Only the process creating it can fetch immediately.
pub(crate) fn open(path: &Path) -> anyhow::Result<Option<Map<String, Value>>> {
  let stored = load(path)?;
  if stored.is_none() {
    save(path, &Map::new())?;
  }
  Ok(stored)
}

/// The stored readings, or `None` when no file exists. A file that holds anything but readings is an error.
fn load(path: &Path) -> anyhow::Result<Option<Map<String, Value>>> {
  let text = match fs::read_to_string(path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
  };
  let readings: Map<String, Value> =
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
  for (key, entry) in &readings {
    check(entry).with_context(|| format!("parsing {}: entry {key}", path.display()))?;
  }
  Ok(Some(readings))
}

/// The parts of an entry that the panel's readers take for granted.
fn check(entry: &Value) -> anyhow::Result<()> {
  ensure!(entry.get(PANEL_PROVIDER).is_some_and(Value::is_string), "no provider");
  ensure!(entry.get("account").is_some_and(Value::is_string), "no account");
  ensure!(entry.get(PANEL_WINDOWS).is_none_or(Value::is_array), "windows is not a list");
  let sampled = entry.get(PANEL_FETCHED_AT).and_then(Value::as_str).context("no sample time")?;
  UtcDateTime::parse(sampled).with_context(|| format!("sample time {sampled:?}"))?;
  Ok(())
}

/// Replaces the file, synced and renamed into place, so a killed server leaves the old file or the new one.
pub(crate) fn save(path: &Path, readings: &Map<String, Value>) -> anyhow::Result<()> {
  let text = serde_json::to_string_pretty(readings).context("serializing the quota readings")?;
  let parent = path.parent().context("the readings path names no directory")?;
  fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
  fsutil::atomic_write_text_synced(path, &text)
    .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn a_saved_file_loads_a_missing_one_is_none_and_a_broken_one_is_replaced() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("state/quota_readings.json");
    assert_eq!(load(&path).unwrap(), None);
    let entry =
      json!({"provider": "claude", "account": "main", "fetched_at": "2026-01-01T00:00:00Z"});
    let readings = Map::from_iter([("claude:main".to_string(), entry)]);
    save(&path, &readings).unwrap();
    assert_eq!(load(&path).unwrap(), Some(readings.clone()));

    for broken in ["{", r#"{"claude:main": 1}"#] {
      fs::write(&path, broken).unwrap();
      let error = load(&path).unwrap_err();
      assert!(format!("{error:#}").contains("quota_readings.json"), "{error:#}");
    }
    save(&path, &readings).unwrap();
    assert_eq!(load(&path).unwrap(), Some(readings));
  }
}
