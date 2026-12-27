//! A stand-in for the live profile backup, as scripts/switch/backup-alive.sh reads it from the processes.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// A process named `restic` that carries the backup's arguments for one home, until it is dropped.
pub struct FakeBackup(Child);

impl FakeBackup {
  pub fn start(home: &Path) -> Self {
    // `read` is a builtin: the shell waits on its stdin with no child that could outlive it.
    let child = Command::new("bash")
      .arg0("restic")
      .args(["-c", "read -r _", "--", "--repo", "repository", "--retry-lock", "1h", "backup"])
      .arg(home)
      .stdin(Stdio::piped())
      .spawn()
      .expect("the fake backup starts");
    FakeBackup(child)
  }
}

impl Drop for FakeBackup {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}
