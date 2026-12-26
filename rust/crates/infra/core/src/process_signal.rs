//! Signals to a process or a process group whose target may already have ended. The kernel answers `ESRCH` for a
//! target with no process left, and the sends here count that as delivered: nothing is left to signal.

use std::collections::HashSet;
use std::path::Path;

use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

use crate::proc_identity;

/// Send `signal` to the process `pid`.
pub fn signal_process(pid: Pid, signal: Signal) -> nix::Result<()> {
  accept_gone(signal::kill(pid, signal))
}

/// Send `signal` to every process in the group `group`.
pub fn signal_group(group: Pid, signal: Signal) -> nix::Result<()> {
  accept_gone(signal::killpg(group, signal))
}

/// Kill `root` and every process descended from it, for a child that stays in its caller's process group. Each process
/// is stopped as it is found, so it can neither fork past the walk nor reap a child and free that pid. A process that
/// left the tree, such as a daemon, is not reached. `root` must be a child that its caller has not reaped.
pub fn kill_tree(root: u32) {
  let Ok(root_pid) = i32::try_from(root) else {
    return;
  };
  // A failed send leaves nothing to do: the caller reports its own reason for the kill.
  let _ = signal_process(Pid::from_raw(root_pid), Signal::SIGSTOP);
  let mut tree = HashSet::from([root]);
  let mut found = vec![root_pid];
  loop {
    let before = found.len();
    // A process that ends during the walk has no stat file left to read, and nothing left to kill.
    let processes = proc_identity::list_process_dirs(Path::new(proc_identity::PROC_ROOT));
    for (pid, _) in processes.into_iter().flatten().flatten() {
      let parent = proc_identity::read_stat_text(pid)
        .ok()
        .and_then(|stat| proc_identity::parse_stat_fields(&stat).ok())
        .map(|fields| fields.parent_pid);
      if parent.is_some_and(|parent| tree.contains(&parent))
        && let Ok(raw) = i32::try_from(pid)
        && tree.insert(pid)
      {
        let _ = signal_process(Pid::from_raw(raw), Signal::SIGSTOP);
        found.push(raw);
      }
    }
    if found.len() == before {
      break;
    }
  }
  for pid in found {
    let _ = signal_process(Pid::from_raw(pid), Signal::SIGKILL);
  }
}

fn accept_gone(sent: nix::Result<()>) -> nix::Result<()> {
  match sent {
    Err(Errno::ESRCH) => Ok(()),
    other => other,
  }
}
