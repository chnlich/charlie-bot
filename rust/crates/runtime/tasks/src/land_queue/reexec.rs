//! The re-execution of a queue wait whose process runs a release binary that `current` no longer names.
//!
//! A release switch leaves a `land queue run` that started before it on the replaced binary, and a config key that only
//! the new release knows then fails that process's next config read. A queue wait calls [`checkpoint`] before each step
//! it takes while it does not hold the turn. On a replaced binary the checkpoint fails with [`ReleaseReplaced`], which
//! unwinds the wait to its command, and the command replaces itself with the release that `current` names. The pid and
//! the queue entry stay, so the `timeout` around the wake still bounds the run, and the entry keeps its place.
//!
//! A step that holds the turn never reaches a checkpoint, so a landing in the middle of its push or merge finishes on
//! the binary that started it.

use std::fmt::{self, Display, Formatter};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Context as _;

/// A queue step found this process running a release binary that `current` no longer names.
#[derive(Debug)]
pub struct ReleaseReplaced {
  /// The binary that `current` names: the program that the process re-executes.
  pub program: PathBuf,
}

impl Display for ReleaseReplaced {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "this process runs a replaced release binary; re-executing {}",
      self.program.display()
    )
  }
}

impl std::error::Error for ReleaseReplaced {}

impl ReleaseReplaced {
  /// Replaces this process with `program`, with the arguments it was started with. Returns only when the exec fails.
  pub fn exec(&self) -> std::io::Error {
    let mut argv = std::env::args_os();
    let argv0 = argv.next().expect("a running process has an argv[0]");
    Command::new(&self.program).arg0(argv0).args(argv).exec()
  }
}

/// Fails with [`ReleaseReplaced`] when this process runs a release binary that `current` no longer names.
pub fn checkpoint() -> anyhow::Result<()> {
  match charliebot_core::running_release::replaced_binary()
    .context("cannot check the running release")?
  {
    Some(program) => Err(ReleaseReplaced { program }.into()),
    None => Ok(()),
  }
}
