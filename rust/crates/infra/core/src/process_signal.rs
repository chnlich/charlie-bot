//! Signals to a process or a process group whose target may already have ended. The kernel answers `ESRCH` for a
//! target with no process left, and both sends here count that as delivered: nothing is left to signal.

use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

/// Send `signal` to the process `pid`.
pub fn signal_process(pid: Pid, signal: Signal) -> nix::Result<()> {
  accept_gone(signal::kill(pid, signal))
}

/// Send `signal` to every process in the group `group`.
pub fn signal_group(group: Pid, signal: Signal) -> nix::Result<()> {
  accept_gone(signal::killpg(group, signal))
}

fn accept_gone(sent: nix::Result<()>) -> nix::Result<()> {
  match sent {
    Err(Errno::ESRCH) => Ok(()),
    other => other,
  }
}
