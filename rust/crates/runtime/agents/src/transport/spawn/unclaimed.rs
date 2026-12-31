//! A spawned process that its caller has not taken yet: dropping it ends the process group and reaps the process.

use std::io::{self, ErrorKind};
use std::sync::mpsc::{self, Receiver, Sender};

use charliebot_core::logging::AGENTS_LOG_TARGET;
use nix::sys::signal::Signal;

use crate::transport::kill::kill_process_group;

/// A spawn's `outcome` on its way to the caller, guarding the unreaped child `pid` until the caller claims it.
pub(super) struct UnclaimedSpawn<T> {
  pid: u32,
  outcome: Option<T>,
  /// Tells a thread that waits to reap the process that the caller took it.
  claim: Sender<()>,
}

impl<T> UnclaimedSpawn<T> {
  /// Also returns the receiver that hears the claim, and disconnects without one once the process is reaped.
  pub(super) fn new(pid: u32, outcome: T) -> (Self, Receiver<()>) {
    let (claim, claimed) = mpsc::channel();
    (Self { pid, outcome: Some(outcome), claim }, claimed)
  }

  pub(super) fn claim(mut self) -> T {
    let outcome = self.outcome.take().expect("a spawn is claimed once");
    // Without a waiting thread the receiver is gone, and there is nobody to tell.
    let _ = self.claim.send(());
    outcome
  }
}

impl<T> Drop for UnclaimedSpawn<T> {
  fn drop(&mut self) {
    if self.outcome.is_none() {
      return;
    }
    let pid = self.pid;
    kill_process_group(pid, Signal::SIGKILL);
    // SAFETY: `kill` reads no memory of ours; `pid` names the child of this spawn, which nothing has reaped.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == -1 {
      let error = io::Error::last_os_error();
      tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "unclaimed_spawn_kill_failed");
    }
    reap_pid(pid);
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, "spawn_owner_gone");
  }
}

/// Wait for the child `pid` and discard its status.
pub(super) fn reap_pid(pid: u32) {
  let mut status = 0;
  loop {
    // SAFETY: `status` is a live local that `waitpid` writes, and a pid that names no child fails with ECHILD.
    let result = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
    if result == pid as libc::pid_t {
      charliebot_core::runtime_signal::note_reaped(pid);
      return;
    }
    let error = io::Error::last_os_error();
    if error.kind() == ErrorKind::Interrupted {
      continue;
    }
    tracing::warn!(target: AGENTS_LOG_TARGET, pid, error = %error, "agent_child_reap_failed");
    return;
  }
}
