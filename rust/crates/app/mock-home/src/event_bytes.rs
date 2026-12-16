//! The event bytes of a home's manifest. The top-level `event_log_bytes` counts each session's live `chat_events.jsonl`
//! and each archive file that holds some of the session's first events, the `data/archives/chat_events.*.jsonl` files
//! that the store reads. A session's row counts its live log only, so the top-level total exceeds the rows by the
//! archive files. `mismatches` reads those files back and fails a manifest whose total is not the rows plus the files.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_store::chat_events::is_chat_events_archive;
use charliebot_store::layout;

use crate::manifest::Manifest;

/// The total size of the archive files in `session_dir`'s archive directory. A session with no archive directory holds
/// none.
fn archive_bytes(session_dir: &Path) -> Result<u64> {
  let dir = layout::archives_dir(session_dir);
  let entries = match fs::read_dir(&dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
    Err(error) => return Err(error).with_context(|| format!("cannot read {}", dir.display())),
  };
  let mut bytes = 0;
  for entry in entries {
    let entry = entry.with_context(|| format!("cannot read an entry of {}", dir.display()))?;
    if is_chat_events_archive(&entry.file_name().to_string_lossy()) {
      let path = entry.path();
      bytes +=
        fs::metadata(&path).with_context(|| format!("cannot stat {}", path.display()))?.len();
    }
  }
  Ok(bytes)
}

/// The mismatch between the manifest's top-level `event_log_bytes` and the sum of its session rows and of the archive
/// files in `session_dirs`, which are the home's session directories. The sum must be exact: a total one byte off
/// fails, and so does a home whose archive files the total leaves out.
pub(crate) fn mismatches(session_dirs: &[PathBuf], manifest: &Manifest) -> Result<Vec<String>> {
  let rows: u64 = manifest.sessions.iter().map(|session| session.event_log_bytes).sum();
  let mut archives = 0;
  for dir in session_dirs {
    archives += archive_bytes(dir)?;
  }
  let sum = rows + archives;
  if manifest.event_log_bytes == sum {
    return Ok(Vec::new());
  }
  Ok(vec![format!(
    "event_log_bytes: manifest {}, but the session rows {rows} plus the archive files {archives} make {sum}",
    manifest.event_log_bytes
  )])
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::manifest::ManifestSession;

  /// A manifest of two sessions, `a` with a live log of 1000 bytes and `b` with one of 600, and the top-level total
  /// `event_log_bytes`.
  fn manifest(event_log_bytes: u64) -> Manifest {
    let session = |id: &str, bytes: u64| ManifestSession {
      id: id.to_string(),
      event_log_bytes: bytes,
      last_message: None,
    };
    Manifest {
      data_version: None,
      seed: 1,
      session_count: 2,
      event_log_bytes,
      sessions: vec![session("a", 1000), session("b", 600)],
      shape: Default::default(),
      language: Default::default(),
      cron_tasks: Vec::new(),
      declared_files: Vec::new(),
      total_bytes: None,
    }
  }

  /// Session `a` holds one archive file of 137 bytes and a non-archive file of 50 bytes, which the total leaves out.
  /// Session `b` holds no archive directory.
  fn home_with_an_archive(home: &Path) -> Vec<PathBuf> {
    let (a, b) = (home.join("a"), home.join("b"));
    let archives = layout::archives_dir(&a);
    fs::create_dir_all(&archives).expect("an archive directory");
    fs::write(archives.join("chat_events.2026-W44.jsonl"), vec![b'x'; 137])
      .expect("an archive file");
    fs::write(archives.join("notes.txt"), vec![b'x'; 50]).expect("a file that is no archive");
    vec![a, b]
  }

  #[test]
  fn a_total_that_adds_the_archive_file_to_the_rows_passes() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let session_dirs = home_with_an_archive(dir.path());
    assert!(mismatches(&session_dirs, &manifest(1000 + 600 + 137)).expect("the check").is_empty());
  }

  /// A total that leaves the archive file out, or sits one byte either side of the sum, fails.
  #[test]
  fn a_total_that_leaves_out_the_archive_file_or_is_off_by_one_names_all_three_numbers() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let session_dirs = home_with_an_archive(dir.path());
    for total in [1000 + 600, 1000 + 600 + 137 - 1, 1000 + 600 + 137 + 1] {
      let failures = mismatches(&session_dirs, &manifest(total)).expect("the check");
      assert_eq!(failures.len(), 1, "{failures:?}");
      for number in [total, 1000 + 600, 137] {
        assert!(failures[0].contains(&number.to_string()), "{number} in {failures:?}");
      }
    }
  }

  #[test]
  fn a_home_with_no_archives_passes_on_the_rows_alone() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let session_dirs = vec![dir.path().join("a"), dir.path().join("b")];
    assert!(mismatches(&session_dirs, &manifest(1600)).expect("the check").is_empty());
  }
}
