//! Whether the running process still runs the release that the `current` link names.
//!
//! A release switch points `current` at the new release and leaves the old release's binary where it was, so a process
//! started before the switch keeps running the old file. [`replaced_binary`] names the binary that `current` names when
//! this process runs a release binary other than that one. A queue wait that outlives a switch asks it at each step.
//!
//! Only a binary under the releases root is a release. A development build or a test binary runs from outside that root
//! and is never replaced. The releases root is the one that [`releases_dir`] names.

use std::io;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::release_start::{CURRENT_LINK_NAME, releases_dir};

/// The name of the `charliebot` executable: the release binary in each release directory, and the
/// program that a command line runs.
pub const BINARY_NAME: &str = "charliebot";

/// The link through which the running process names its own executable.
const RUNNING_EXE: &str = "/proc/self/exe";

/// The binary that the `current` link names under `releases`, as a path through the link.
fn current_binary_in(releases: &Path) -> PathBuf {
  releases.join(CURRENT_LINK_NAME).join(BINARY_NAME)
}

/// The binary that `current` names now, when the process whose executable link is `exe` runs a release binary under
/// `releases` that is not the file `current` names. Returns `Ok(None)` when the process runs that file, or a binary
/// outside the releases root, or when the releases root does not exist.
pub fn replaced_binary_in(releases: &Path, exe: &Path) -> io::Result<Option<PathBuf>> {
  let root = match releases.canonicalize() {
    Ok(root) => root,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(error),
  };
  // The link names the file that the process runs, with a " (deleted)" suffix once a prune has unlinked it.
  if !std::fs::read_link(exe)?.starts_with(&root) {
    return Ok(None);
  }
  let named = current_binary_in(&root);
  // Stat follows `exe` to the inode that the process maps, so an unlinked binary still compares by identity.
  let running = std::fs::metadata(exe)?;
  let current = std::fs::metadata(&named).map_err(|error| {
    io::Error::new(
      error.kind(),
      format!("the release that `current` names cannot be read: {}: {error}", named.display()),
    )
  })?;
  let same_file = running.dev() == current.dev() && running.ino() == current.ino();
  Ok((!same_file).then_some(named))
}

/// The binary that `current` names now, when this process runs a release binary that it no longer names.
pub fn replaced_binary() -> io::Result<Option<PathBuf>> {
  replaced_binary_in(&releases_dir(), Path::new(RUNNING_EXE))
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::symlink;

  use tempfile::TempDir;

  use super::*;

  /// A releases root with the release directories `first` and `second`, each holding its own binary file, and a
  /// `current` link that names `first`. The link `running` names `first`'s binary, as the process's executable link does.
  struct Fixture {
    _dir: TempDir,
    base: PathBuf,
    running: PathBuf,
  }

  impl Fixture {
    fn new() -> Fixture {
      let dir = tempfile::tempdir().unwrap();
      let base = dir.path().canonicalize().unwrap();
      let releases = base.join("releases");
      for release in ["first", "second"] {
        std::fs::create_dir_all(releases.join(release)).unwrap();
        std::fs::write(releases.join(release).join(BINARY_NAME), format!("binary {release}"))
          .unwrap();
      }
      symlink("first", releases.join(CURRENT_LINK_NAME)).unwrap();
      let running = base.join("running");
      symlink(releases.join("first").join(BINARY_NAME), &running).unwrap();
      Fixture { _dir: dir, base, running }
    }

    fn releases(&self) -> PathBuf {
      self.base.join("releases")
    }

    fn repoint_current(&self, release: &str) {
      let link = self.releases().join(CURRENT_LINK_NAME);
      std::fs::remove_file(&link).unwrap();
      symlink(release, &link).unwrap();
    }
  }

  #[test]
  fn the_binary_that_current_names_is_not_replaced() {
    let fixture = Fixture::new();

    let replaced = replaced_binary_in(&fixture.releases(), &fixture.running).unwrap();

    assert_eq!(replaced, None);
  }

  #[test]
  fn a_binary_that_current_no_longer_names_is_replaced_by_the_one_it_names() {
    let fixture = Fixture::new();
    fixture.repoint_current("second");

    let replaced = replaced_binary_in(&fixture.releases(), &fixture.running).unwrap();

    assert_eq!(replaced, Some(fixture.releases().join(CURRENT_LINK_NAME).join(BINARY_NAME)));
  }

  #[test]
  fn a_binary_outside_the_releases_root_is_not_a_release() {
    let fixture = Fixture::new();
    let other = fixture.base.join("development-build");
    std::fs::write(&other, "development").unwrap();
    std::fs::remove_file(&fixture.running).unwrap();
    symlink(&other, &fixture.running).unwrap();
    fixture.repoint_current("second");

    let replaced = replaced_binary_in(&fixture.releases(), &fixture.running).unwrap();

    assert_eq!(replaced, None);
  }

  #[test]
  fn a_missing_releases_root_names_no_replacement() {
    let fixture = Fixture::new();
    let missing = fixture.base.join("no-releases");

    let replaced = replaced_binary_in(&missing, &fixture.running).unwrap();

    assert_eq!(replaced, None);
  }

  #[test]
  fn a_missing_current_link_under_the_root_is_an_error() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.releases().join(CURRENT_LINK_NAME)).unwrap();

    let error = replaced_binary_in(&fixture.releases(), &fixture.running).unwrap_err();

    assert!(
      format!("{error:#}").contains("the release that `current` names cannot be read"),
      "{error:#}"
    );
  }
}
