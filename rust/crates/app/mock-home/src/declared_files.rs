//! The files that a version 19 home declares beside its sessions. The manifest lists each one by its path relative to
//! the home root and its size in bytes, and `total_bytes` is the sum of those sizes. `mismatches` reads each declared
//! file back and asserts its size and the sum. A home of an earlier version declares no file and writes no total. The
//! sessions' event logs are not part of this total: the manifest's `event_log_bytes` keeps its meaning in every
//! version.

use std::fs;
use std::path::{Component, Path};

use anyhow::{Context, Result};

use crate::DataVersion;
use crate::bubble_and_pending;
use crate::card_target;
use crate::claude_credential;
use crate::manifest::{DeclaredFile, Manifest};
use crate::usage_ledger::LEDGER_FILE;

/// What a home's manifest declares: its files, and their total byte count when the version declares files.
pub(crate) struct Declaration {
  pub files: Vec<DeclaredFile>,
  pub total_bytes: Option<u64>,
}

/// Declares the files of the staged home at `home`: the usage ledger and the Claude credential at the root, and the
/// artifact page of the fixture session `fixture`, and from version 20 the card target's two pages. Each size is read after the file is written. A version before 19
/// declares none.
pub(crate) fn declare(
  home: &Path,
  data_version: DataVersion,
  fixture: Option<&str>,
) -> Result<Declaration> {
  if !data_version.declares_files() {
    return Ok(Declaration { files: Vec::new(), total_bytes: None });
  }
  let fixture = fixture
    .context("a version 19 home holds its fixture session, which names the artifact page")?;
  let mut paths = vec![
    LEDGER_FILE.to_string(),
    claude_credential::credential_path(),
    bubble_and_pending::artifact_path(fixture),
  ];
  if data_version.seeds_card_target() {
    paths.extend(card_target::artifact_paths());
  }
  let mut files = Vec::with_capacity(paths.len());
  for path in paths {
    let bytes = fs::metadata(home.join(&path))
      .with_context(|| format!("cannot stat the declared file {path}"))?
      .len();
    files.push(DeclaredFile { path, bytes });
  }
  let total_bytes = declared_bytes(&files);
  Ok(Declaration { files, total_bytes: Some(total_bytes) })
}

/// The bytes of `files` together.
fn declared_bytes(files: &[DeclaredFile]) -> u64 {
  files.iter().map(|file| file.bytes).sum()
}

/// Whether `path` names a file under the home root: a relative path whose components are all names, with no root, `.`
/// or `..`.
pub(crate) fn is_under_home(path: &str) -> bool {
  !path.is_empty()
    && Path::new(path).components().all(|component| matches!(component, Component::Normal(_)))
}

/// The mismatches between a home's declared files and its manifest, with each declared file read from `home`. Each
/// declared path must be under the home root and name a file of the declared size. `total_bytes` must be the sum of the
/// declared sizes. A manifest without a total declares no file.
pub(crate) fn mismatches(home: &Path, manifest: &Manifest) -> Vec<String> {
  let mut failures = Vec::new();
  let Some(total) = manifest.total_bytes else {
    if !manifest.declared_files.is_empty() {
      failures.push("total: the manifest declares files but no total_bytes".to_string());
    }
    return failures;
  };
  for file in &manifest.declared_files {
    if !is_under_home(&file.path) {
      failures
        .push(format!("declared file {}: the path is not relative to the home root", file.path));
      continue;
    }
    match fs::metadata(home.join(&file.path)) {
      Ok(metadata) if metadata.len() == file.bytes => {}
      Ok(metadata) => failures.push(format!(
        "declared file {}: the manifest declares {} bytes, the file holds {}",
        file.path,
        file.bytes,
        metadata.len()
      )),
      Err(error) => failures.push(format!("declared file {}: {error}", file.path)),
    }
  }
  let sum = declared_bytes(&manifest.declared_files);
  if total != sum {
    failures.push(format!("total: total_bytes is {total}, the declared files add up to {sum}"));
  }
  failures
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use crate::manifest::ManifestSession;
  use crate::{Language, Shape};

  fn manifest(total: Option<u64>, declared_files: Vec<DeclaredFile>) -> Manifest {
    Manifest {
      data_version: Some("19".to_string()),
      seed: 1,
      session_count: 1,
      event_log_bytes: 100,
      sessions: vec![ManifestSession {
        id: "s".to_string(),
        event_log_bytes: 100,
        last_message: None,
      }],
      shape: Shape::ServeTaskTree,
      language: Language::Mixed,
      cron_tasks: Vec::new(),
      declared_files,
      total_bytes: total,
    }
  }

  /// The check passes a total that is the sum of the declared sizes, and names a total that is off by one byte, a
  /// declared size that the file does not hold, and a declared path that leaves the home root.
  #[test]
  fn the_declared_sizes_add_up_to_the_total_and_each_path_stays_under_the_home() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(LEDGER_FILE), [0u8; 10]).unwrap();
    fs::create_dir_all(dir.path().join(".claude")).unwrap();
    fs::write(dir.path().join(claude_credential::credential_path()), [0u8; 4]).unwrap();
    let files = vec![
      DeclaredFile { path: LEDGER_FILE.to_string(), bytes: 10 },
      DeclaredFile { path: claude_credential::credential_path(), bytes: 4 },
    ];
    assert!(mismatches(dir.path(), &manifest(Some(14), files.clone())).is_empty());
    assert_eq!(
      mismatches(dir.path(), &manifest(Some(13), files.clone())).len(),
      1,
      "one byte off the total"
    );

    let mut wrong_size = files.clone();
    wrong_size[1].bytes = 5;
    let failures = mismatches(dir.path(), &manifest(Some(15), wrong_size));
    assert!(failures.iter().any(|failure| failure.contains("declares 5 bytes")), "{failures:?}");

    let escaped = vec![DeclaredFile { path: "/etc/hosts".to_string(), bytes: 0 }];
    let failures = mismatches(dir.path(), &manifest(Some(0), escaped));
    assert!(
      failures.iter().any(|failure| failure.contains("not relative to the home root")),
      "{failures:?}"
    );
  }

  #[test]
  fn only_names_under_the_home_root_are_relative() {
    assert!(is_under_home(LEDGER_FILE));
    assert!(is_under_home(&claude_credential::credential_path()));
    assert!(!is_under_home("/abs/usage_ledger.sqlite3"));
    assert!(!is_under_home("../usage_ledger.sqlite3"));
    assert!(!is_under_home("a/../../usage_ledger.sqlite3"));
    assert!(!is_under_home(""));
  }
}
