//! A stand-in for a running disk sweep: a process holding the home's sweep sign lock, as an apply run of the
//! `disk_sweep` handler takes it (rust/crates/features/disk_sweep/src/sign.rs).

use std::path::Path;
use std::process::{Child, Command, Stdio};

/// A process holding the exclusive lock of the home's `run/disk-sweep.lock`, until it is dropped. The kernel drops
/// the lock when the process dies, as it does for a server killed mid-sweep.
pub struct FakeSweep(Child);

impl FakeSweep {
  /// Holds the sign of `home`, creating its `run` directory when absent.
  pub fn start(home: &Path) -> Self {
    let run = home.join("run");
    std::fs::create_dir_all(&run).expect("the home's run directory");
    let lock = run.join("disk-sweep.lock");
    // `exec` leaves one process holding the descriptor, so killing it releases the lock at once.
    let child = Command::new("bash")
      .args(["-c", "exec {fd}<>\"$1\" && flock -x \"$fd\" && exec sleep 300", "_"])
      .arg(&lock)
      .stdin(Stdio::null())
      .spawn()
      .expect("the fake sweep starts");
    FakeSweep(child)
  }
}

impl Drop for FakeSweep {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}
