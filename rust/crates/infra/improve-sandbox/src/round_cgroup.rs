//! The round's cgroup: the directory that the runner makes under the user's delegated cgroup base before the write boundary
//! starts. The runner names it in every call with `--round-cgroup`, so the boundary adds that one directory to its writes
//! and no other path. The guarded commands of the round make their call cgroups inside it.

use std::ffi::OsStr;
use std::path::PathBuf;

use anyhow::{Result, bail};

/// The round cgroup that `path` names: an absolute path to an existing directory. An empty, relative or missing path stops
/// the program before the boundary starts, so no round runs without the cgroup its guarded commands need.
pub fn round_cgroup(path: &OsStr) -> Result<PathBuf> {
  let path = PathBuf::from(path);
  if path.as_os_str().is_empty() || !path.is_absolute() {
    bail!(
      "--round-cgroup must name an absolute directory, got {:?}; the boundary does not start",
      path
    );
  }
  if !path.is_dir() {
    bail!("--round-cgroup names no directory: {}; the boundary does not start", path.display());
  }
  Ok(path)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_existing_absolute_directory_is_the_round_cgroup() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    assert_eq!(round_cgroup(dir.path().as_os_str()).expect("the round cgroup"), dir.path());
  }

  #[test]
  fn an_empty_relative_or_missing_path_is_refused() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    assert!(round_cgroup(OsStr::new("")).is_err());
    assert!(round_cgroup(OsStr::new("relative/cgroup")).is_err());
    let missing = dir.path().join("missing");
    let refusal = round_cgroup(missing.as_os_str()).unwrap_err().to_string();
    assert!(refusal.contains("names no directory"), "{refusal}");
  }
}
