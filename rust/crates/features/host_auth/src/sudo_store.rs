//! The request files: one JSON file per request under `<home>/host_auth_requests/`.
//!
//! The directory is mode 0700 and each file is mode 0600. A write goes to a dot-prefixed temporary file that is renamed
//! over the record, so a reader sees either the old record or the new one.

use std::fs::{self, DirBuilder, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::fsutil;

use crate::sudo_request::{SudoRecord, fingerprint};

/// The directory name under the profile home.
pub const DIR_NAME: &str = "host_auth_requests";

fn dir_of(home: &Path) -> PathBuf {
  home.join(DIR_NAME)
}

fn file_of(home: &Path, id: &str) -> PathBuf {
  dir_of(home).join(format!("{id}.json"))
}

/// Creates the request directory with owner-only permissions. An existing directory is brought to that mode too.
fn ensure_dir(home: &Path) -> anyhow::Result<PathBuf> {
  let dir = dir_of(home);
  DirBuilder::new()
    .recursive(true)
    .mode(0o700)
    .create(&dir)
    .with_context(|| format!("creating {}", dir.display()))?;
  fs::set_permissions(&dir, Permissions::from_mode(0o700))
    .with_context(|| format!("chmod {}", dir.display()))?;
  Ok(dir)
}

/// Writes the record atomically through `fsutil::atomic_write_mode`: an owner-only sibling is synced and renamed over the
/// record file, and the directory is synced after the rename.
pub fn write(home: &Path, record: &SudoRecord) -> anyhow::Result<()> {
  let dir = ensure_dir(home)?;
  let target = dir.join(format!("{}.json", record.id));
  let body = serde_json::to_vec_pretty(record).context("serializing a sudo request")?;
  fsutil::atomic_write_mode(&target, &body, 0o600)
    .with_context(|| format!("writing {}", target.display()))?;
  Ok(())
}

/// The record that a file's bytes hold, with its fingerprint computed from the host, command and time limit in those
/// bytes. Any process of this user can rewrite the file and leave the stored fingerprint as it was, so that one cannot
/// show whether the command is still the one the page showed.
fn parse(path: &Path, bytes: &[u8]) -> anyhow::Result<SudoRecord> {
  let mut record: SudoRecord =
    serde_json::from_slice(bytes).with_context(|| format!("parsing {}", path.display()))?;
  record.sha256 = fingerprint(&record.host, &record.command, record.timeout_sec);
  Ok(record)
}

/// The record of one request, or `None` when no file holds it.
pub fn read(home: &Path, id: &str) -> anyhow::Result<Option<SudoRecord>> {
  let path = file_of(home, id);
  match fs::read(&path) {
    Ok(bytes) => Ok(Some(parse(&path, &bytes)?)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
  }
}

/// Every request file of the profile, in no particular order. Temporary files are skipped.
pub fn list(home: &Path) -> anyhow::Result<Vec<SudoRecord>> {
  let dir = dir_of(home);
  let entries = match fs::read_dir(&dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error).with_context(|| format!("listing {}", dir.display())),
  };
  let mut records = Vec::new();
  for entry in entries {
    let path = entry.with_context(|| format!("listing {}", dir.display()))?.path();
    let is_record = path.extension().is_some_and(|extension| extension == "json")
      && !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.'));
    if !is_record {
      continue;
    }
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    records.push(parse(&path, &bytes)?);
  }
  Ok(records)
}

/// Deletes the file of one request. A missing file is not an error.
pub fn remove(home: &Path, id: &str) -> anyhow::Result<()> {
  let path = file_of(home, id);
  match fs::remove_file(&path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
    Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
  }
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::PermissionsExt;

  use time::OffsetDateTime;

  use super::*;
  use crate::sudo_request::{Status, rfc3339};

  fn record(id: &str) -> SudoRecord {
    let now = rfc3339(OffsetDateTime::now_utc());
    SudoRecord {
      passwordless: false,
      id: id.to_string(),
      session_id: "s1".to_string(),
      host: "host-a".to_string(),
      command: "swapon --show".to_string(),
      sha256: fingerprint("host-a", "swapon --show", 300),
      reason: "r".to_string(),
      rollback: "r".to_string(),
      change_ticket: None,
      timeout_sec: 300,
      status: Status::Pending,
      created_at: now.clone(),
      expires_at: None,
      decided_at: None,
      finished_at: None,
      exit_code: None,
      output_summary: None,
    }
  }

  #[test]
  fn a_written_record_reads_back_and_the_files_are_owner_only() {
    let home = tempfile::tempdir().unwrap();
    write(home.path(), &record("sr_a1b2c3d4e5f6")).unwrap();
    let back = read(home.path(), "sr_a1b2c3d4e5f6").unwrap().expect("the record exists");
    assert_eq!(back.command, "swapon --show");
    let dir_mode = fs::metadata(dir_of(home.path())).unwrap().permissions().mode() & 0o777;
    let file_mode =
      fs::metadata(file_of(home.path(), "sr_a1b2c3d4e5f6")).unwrap().permissions().mode() & 0o777;
    assert_eq!((dir_mode, file_mode), (0o700, 0o600));
    assert_eq!(list(home.path()).unwrap().len(), 1, "the temporary file is not a record");
  }

  #[test]
  fn a_missing_record_reads_as_none_and_a_removed_one_is_gone() {
    let home = tempfile::tempdir().unwrap();
    assert!(read(home.path(), "sr_000000000000").unwrap().is_none());
    write(home.path(), &record("sr_a1b2c3d4e5f6")).unwrap();
    remove(home.path(), "sr_a1b2c3d4e5f6").unwrap();
    assert!(read(home.path(), "sr_a1b2c3d4e5f6").unwrap().is_none());
    remove(home.path(), "sr_a1b2c3d4e5f6").unwrap();
  }
}
