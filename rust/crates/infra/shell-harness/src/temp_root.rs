//! The temporary roots that script tests make and remove. A `TempRoot` owns one directory: its drop removes it however
//! the test ends, and the keep switch keeps a panicked test's root for inspection.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// The environment switch that keeps the temporary roots of a failed test for inspection. `1` keeps them; any other
/// value, or none, removes them when the test ends.
pub const KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV: &str = "KEEP_FAILED_SCRIPT_TEST_ROOTS";

/// How long removing a root waits for the processes that the test killed to stop writing into it.
const ROOT_REMOVE_TIMEOUT: Duration = Duration::from_secs(10);

/// A temporary directory that its owner removes when it drops, whether the test passed, failed or panicked. Every
/// temporary root of a script test is made through this type, so creation and removal have one owner.
pub struct TempRoot {
  path: PathBuf,
}

impl TempRoot {
  /// A new directory named by `builder`, made in the temporary directory.
  pub fn new(builder: &tempfile::Builder<'_, '_>) -> Self {
    Self::in_dir(builder, &env::temp_dir())
  }

  /// A new directory named by `builder`, made in `parent`.
  pub fn in_dir(builder: &tempfile::Builder<'_, '_>, parent: &Path) -> Self {
    let dir =
      builder.tempdir_in(parent).unwrap_or_else(|error| panic!("a temporary root in {}: {error}", parent.display()));
    Self { path: dir.keep() }
  }

  /// The path of the directory.
  pub fn path(&self) -> &Path {
    &self.path
  }
}

impl Drop for TempRoot {
  fn drop(&mut self) {
    let keep = env::var(KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV).as_deref() == Ok("1");
    finish_root(&self.path, thread::panicking(), keep);
  }
}

/// Removes `path` unless the test panicked and `keep` is set. A removal that fails panics, unless the test already
/// panicked: then the failure is printed beside the test's own panic, so it does not abort the process.
fn finish_root(path: &Path, panicking: bool, keep: bool) {
  if panicking && keep {
    eprintln!("kept {} for inspection ({KEEP_FAILED_SCRIPT_TEST_ROOTS_ENV}=1)", path.display());
    return;
  }
  if let Err(error) = remove_root(path) {
    let message = format!("cannot remove {}: {error}", path.display());
    if panicking {
      eprintln!("{message}");
    } else {
      panic!("{message}");
    }
  }
}

/// Removes `path` and everything in it. A process that the test killed may still be writing into the root, and a
/// removal that races with it fails with ENOTEMPTY until that process ends. So the removal retries for up to
/// `ROOT_REMOVE_TIMEOUT`, and the last error is returned when the root still stands.
fn remove_root(path: &Path) -> io::Result<()> {
  let deadline = Instant::now() + ROOT_REMOVE_TIMEOUT;
  loop {
    match fs::remove_dir_all(path) {
      Ok(()) => return Ok(()),
      Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
      Err(error) if Instant::now() >= deadline => return Err(error),
      Err(_) => thread::sleep(Duration::from_millis(20)),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The keep switch keeps the root of a test that panicked and removes every other root.
  #[test]
  fn the_keep_switch_keeps_only_the_root_of_a_panicked_test() {
    let make = || tempfile::Builder::new().prefix("keep-switch-").tempdir().expect("a root").keep();
    let kept = make();
    finish_root(&kept, true, true);
    assert!(kept.is_dir(), "a panicked test with the switch on keeps its root");
    let removed_on_success = make();
    finish_root(&removed_on_success, false, true);
    assert!(!removed_on_success.exists(), "a passing test removes its root even with the switch on");
    let removed_when_off = make();
    finish_root(&removed_when_off, true, false);
    assert!(!removed_when_off.exists(), "a panicked test removes its root with the switch off");
    fs::remove_dir_all(&kept).expect("remove the kept root");
  }
}
