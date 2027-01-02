//! The sign of a long job that a release switch waits for: a kernel file lock that an apply run of the disk sweep and a
//! run of the session-file move each hold, so a switch outside the server process can tell that one runs, and the two
//! never run together. The lock lives in the profile home's `run` directory, and the kernel drops it when the holding
//! process dies, so a dead server leaves no sign and no cleanup step is needed. `scripts/switch-server.sh` and
//! `scripts/release-follow.sh` read it through `sweep_alive` in `scripts/switch/backup-alive.sh`, which names the same
//! file.

use std::path::{Path, PathBuf};
use std::{fs, io};

use crate::fsutil::{self, ExclusiveLock};
use crate::home::RUN_STATE_DIR_NAME;

/// The sign's file name under the profile home's `run` directory. The switch scripts probe the same path, so the
/// name is a contract with them.
const LOCK_FILE_NAME: &str = "disk-sweep.lock";

/// The sign's path in the profile home `home`.
pub fn lock_path(home: &Path) -> PathBuf {
  home.join(RUN_STATE_DIR_NAME).join(LOCK_FILE_NAME)
}

/// Takes the sign, blocking while another holder of the home has it. The returned guard keeps the lock until it
/// drops, which the kernel also does when the holding process dies.
pub fn hold(home: &Path) -> io::Result<ExclusiveLock> {
  let path = lock_path(home);
  fs::create_dir_all(path.parent().expect("the lock path has a parent directory"))?;
  fsutil::lock_exclusive(&path)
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

  #[test]
  fn the_sign_is_held_until_the_guard_drops() {
    let home = tempfile::tempdir().expect("the home");
    let sign = hold(home.path()).expect("the sign is taken");
    let path = lock_path(home.path());
    assert!(!probe_free(&path), "a probe finds the held sign");
    drop(sign);
    assert!(probe_free(&path), "the sign is free after the holder");
  }

  #[test]
  fn a_second_holder_waits_for_the_first() {
    let home = tempfile::tempdir().expect("the home");
    let first = hold(home.path()).expect("the first sign is taken");
    let waiting_home = home.path().to_path_buf();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let waiting = std::thread::spawn(move || {
      started_tx.send(()).expect("signal start");
      hold(&waiting_home)
    });
    started_rx.recv().expect("waiting thread started");
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(!waiting.is_finished(), "the second holder waits for the first");
    drop(first);
    waiting.join().expect("the waiting thread ends").expect("the second sign is taken");
  }
}
