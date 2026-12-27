//! A stand-in for the live profile backup, as scripts/switch/backup-alive.sh reads it from the processes.

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// A process named `restic` that carries the arguments of one restic command, until it is dropped.
pub struct FakeBackup(Child);

impl FakeBackup {
  /// The backup's first step for `home`.
  pub fn start(home: &Path) -> Self {
    let mut command = Self::command();
    command.arg("backup").arg(home);
    Self::spawn(command)
  }

  /// The backup's second step, started by a server whose environment has `home` as HOME and `charliebot_home` as
  /// CHARLIEBOT_HOME.
  pub fn forget(home: &Path, charliebot_home: Option<&Path>) -> Self {
    let mut command = Self::command();
    command.args(["forget", "--keep-daily", "3", "--prune"]).env("HOME", home);
    match charliebot_home {
      Some(path) => command.env("CHARLIEBOT_HOME", path),
      None => command.env_remove("CHARLIEBOT_HOME"),
    };
    Self::spawn(command)
  }

  /// A restore of the latest snapshot of `home`.
  pub fn restore(home: &Path) -> Self {
    let mut command = Self::command();
    command.arg("restore").arg(format!("latest:{}", home.display())).env("CHARLIEBOT_HOME", home);
    Self::spawn(command)
  }

  fn command() -> Command {
    // `read` is a builtin: the shell waits on its stdin with no child that could outlive it.
    let mut command = Command::new("bash");
    command.arg0("restic").args([
      "-c",
      "read -r _",
      "--",
      "--repo",
      "repository",
      "--retry-lock",
      "1h",
    ]);
    command
  }

  fn spawn(mut command: Command) -> Self {
    let child = command.stdin(Stdio::piped()).spawn().expect("the fake backup starts");
    FakeBackup(child)
  }
}

impl Drop for FakeBackup {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}
