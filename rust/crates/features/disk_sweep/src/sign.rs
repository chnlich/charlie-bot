//! The disk sweep's sign for the release switch: a kernel file lock an apply run holds for its whole sweep, so a
//! switch outside the server process can tell that a sweep runs. The lock lives in the profile home's `run`
//! directory, and the kernel drops it when the server dies, so a dead server leaves no sign and no cleanup step is
//! needed. `scripts/switch-server.sh` and `scripts/release-follow.sh` read it through `sweep_alive` in
//! `scripts/switch/backup-alive.sh`, which names the same file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::fsutil::{self, ExclusiveLock};
use charliebot_core::home::RUN_STATE_DIR_NAME;

/// The sign's file name under the profile home's `run` directory. The switch scripts probe the same path, so the
/// name is a contract with them.
pub const LOCK_FILE_NAME: &str = "disk-sweep.lock";

/// The sign's path in the profile home `home`.
pub fn lock_path(home: &Path) -> PathBuf {
  home.join(RUN_STATE_DIR_NAME).join(LOCK_FILE_NAME)
}

/// Takes the sign for an apply run, waiting while another sweep of the home holds it. The returned guard keeps the
/// lock until it drops, which the kernel also does when the holding process dies.
pub async fn hold(home: &Path) -> Result<ExclusiveLock> {
  let path = lock_path(home);
  let run_dir = path.parent().expect("the lock path has a parent directory").to_path_buf();
  tokio::task::spawn_blocking(move || {
    fs::create_dir_all(&run_dir)
      .with_context(|| format!("creating the run directory {}", run_dir.display()))?;
    fsutil::lock_exclusive(&path)
      .with_context(|| format!("taking the disk sweep sign {}", path.display()))
  })
  .await
  .context("the disk sweep sign task panicked")?
}

#[cfg(test)]
mod tests {
  use std::fs::OpenOptions;

  use nix::errno::Errno;
  use nix::fcntl::{Flock, FlockArg};

  use super::*;

  /// Whether a non-blocking shared probe of `path` finds no exclusive holder, as `sweep_alive` reads the sign: a
  /// held exclusive lock refuses the probe, and shared probe locks never refuse each other.
  fn probe_free(path: &Path) -> bool {
    let file = OpenOptions::new().read(true).write(true).open(path).expect("the sign file opens");
    match Flock::lock(file, FlockArg::LockSharedNonblock) {
      Ok(_) => true,
      Err((_, Errno::EWOULDBLOCK)) => false,
      Err((_, errno)) => panic!("the probe failed: {errno}"),
    }
  }

  #[tokio::test]
  async fn the_sign_is_held_until_the_guard_drops() {
    let home = tempfile::tempdir().expect("the home");
    let sign = hold(home.path()).await.expect("the sign is taken");
    let path = lock_path(home.path());
    assert!(path.is_file(), "the sign file exists while the sweep runs");
    assert!(!probe_free(&path), "a probe finds the held sign");
    drop(sign);
    assert!(probe_free(&path), "the sign is free after the sweep");
  }

  #[tokio::test]
  async fn a_second_sweep_waits_for_the_first_sign() {
    let home = tempfile::tempdir().expect("the home");
    let first = hold(home.path()).await.expect("the first sign is taken");
    let waiting_home = home.path().to_path_buf();
    let waiting = tokio::spawn(async move { hold(&waiting_home).await });
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished(), "the second sweep waits for the first");
    drop(first);
    waiting.await.expect("the waiting task ends").expect("the second sign is taken");
  }

  #[tokio::test]
  async fn the_run_directory_is_created_for_the_sign() {
    let home = tempfile::tempdir().expect("the home");
    let sign = hold(home.path()).await.expect("the sign is taken");
    assert!(lock_path(home.path()).is_file());
    drop(sign);
  }
}
