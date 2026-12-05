//! A readback's process tree: the process group its root leads, and the descendants that left that group. A readback that
//! its timeout ends takes the whole tree with it. The supervisor's children are tracked, so its reaping of orphans leaves
//! the children that its own gate runs for.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::Duration;

use charliebot_core::proc_identity::{PROC_ROOT, list_process_dirs, parse_stat_fields, read_stat_text};

pub const SUPERVISOR_ARG: &str = "--host-auth-readback-supervisor";
pub const ROUTE_ERROR_PREFIX: &str = "\0host-auth-readback-route-error: ";

/// The children that a tracked run started and has not yet waited for. The orphan reap leaves them to their run.
static TRACKED: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// `run_tracked`: run `command` to its output, with its child registered so the orphan reap of the supervisor leaves it to
/// this call. The child is waited for here, before it leaves the registry.
pub fn run_tracked(command: &mut Command) -> io::Result<Output> {
  let child = {
    let mut tracked = TRACKED.lock().expect("the tracked-child set is never poisoned");
    let child = command.spawn()?;
    tracked.insert(child.id());
    child
  };
  let pid = child.id();
  let output = child.wait_with_output();
  TRACKED.lock().expect("the tracked-child set is never poisoned").remove(&pid);
  output
}

/// `reap_orphans`: wait for every process that `parent` still has as a child, the orphans its command left behind included,
/// and reap each one that has exited. A child a tracked run owns is left to that run.
pub fn reap_orphans(parent: u32) -> io::Result<()> {
  loop {
    let children = children_of(parent)?;
    if children.is_empty() {
      return Ok(());
    }
    {
      let tracked = TRACKED.lock().expect("the tracked-child set is never poisoned");
      for (pid, exited) in children {
        if exited && !tracked.contains(&pid) {
          let mut status = 0;
          // SAFETY: waitpid reaps one exited child of this process and writes only the local status.
          if unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) } < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ECHILD) {
              return Err(error);
            }
          }
        }
      }
    }
    thread::sleep(Duration::from_millis(10));
  }
}

/// The direct children of `parent` from `/proc`, each with whether it has exited and waits to be reaped.
fn children_of(parent: u32) -> io::Result<Vec<(u32, bool)>> {
  let mut children = Vec::new();
  for entry in list_process_dirs(Path::new(PROC_ROOT))? {
    let (pid, _) = entry?;
    let stat = match read_stat_text(pid) {
      Ok(stat) => stat,
      Err(error) if is_gone(&error) => continue,
      Err(error) => return Err(error),
    };
    let fields =
      parse_stat_fields(&stat).map_err(|error| io::Error::other(format!("the stat of process {pid} {error}")))?;
    if fields.parent_pid == parent {
      children.push((pid, fields.state == 'Z'));
    }
  }
  Ok(children)
}

/// SIGKILL to every descendant of `root`, `root` itself excluded. A supervisor ends its command's tree this way and stays
/// alive to report.
pub fn kill_descendants(root: u32) -> io::Result<()> {
  for pid in descendants(root)? {
    send_sigkill(pid as libc::pid_t, false)?;
  }
  Ok(())
}

/// SIGKILL to every descendant of `root` and the process group `root` leads.
///
/// `root` must lead its own process group, as `spawn` makes it. The descendants are listed from `/proc` before any signal
/// goes out, because a killed parent hands its children to another process. A target already gone is not an error.
pub fn kill_tree(root: u32) -> io::Result<()> {
  let members = descendants(root);
  for pid in members? {
    send_sigkill(pid as libc::pid_t, false)?;
  }
  send_sigkill(root as libc::pid_t, true)?;
  Ok(())
}

/// SIGKILL to the process group `target` when `group`, else to the process `target`.
fn send_sigkill(target: libc::pid_t, group: bool) -> io::Result<()> {
  // SAFETY: kill and killpg send one signal. They touch only the kernel's process table.
  let sent = unsafe { if group { libc::killpg(target, libc::SIGKILL) } else { libc::kill(target, libc::SIGKILL) } };
  if sent == -1 {
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ESRCH) {
      return Err(error);
    }
  }
  Ok(())
}

/// Every process below `root` by the parent links `/proc` reports, `root` excluded.
fn descendants(root: u32) -> io::Result<Vec<u32>> {
  let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
  for entry in list_process_dirs(Path::new(PROC_ROOT))? {
    let (pid, _) = entry?;
    if let Some(parent) = parent_of(pid)? {
      children.entry(parent).or_default().push(pid);
    }
  }
  let mut found = Vec::new();
  let mut frontier = vec![root];
  while let Some(parent) = frontier.pop() {
    let child_pids = children.get(&parent).into_iter().flatten();
    for &child in child_pids {
      found.push(child);
      frontier.push(child);
    }
  }
  Ok(found)
}

/// Whether a read of a `/proc/<pid>` entry failed because the process is gone. The entry is missing once the process is
/// reaped, and procfs answers ESRCH to a read of an entry whose task exited after the open. Every other error is a
/// failure for the caller.
fn is_gone(error: &io::Error) -> bool {
  error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

/// The parent of `pid` from `/proc/<pid>/stat`, or `None` once the process is gone.
fn parent_of(pid: u32) -> io::Result<Option<u32>> {
  let stat = match read_stat_text(pid) {
    Ok(stat) => stat,
    Err(error) if is_gone(&error) => return Ok(None),
    Err(error) => return Err(error),
  };
  let fields =
    parse_stat_fields(&stat).map_err(|error| io::Error::other(format!("the stat of process {pid} {error}")))?;
  Ok(Some(fields.parent_pid))
}

/// Whether `pid` still runs. A zombie has ended, so it does not count.
#[cfg(test)]
pub(crate) fn is_running(pid: u32) -> bool {
  match read_stat_text(pid) {
    Ok(stat) => parse_stat_fields(&stat).is_ok_and(|fields| fields.state != 'Z'),
    Err(error) if is_gone(&error) => false,
    Err(error) => panic!("reading the stat of process {pid} failed: {error}"),
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::time::Duration;

  use tempfile::TempDir;

  use super::*;

  /// The pid a script wrote to `path`, once it has written it.
  async fn pid_in(path: &std::path::Path) -> u32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
      if let Ok(text) = fs::read_to_string(path)
        && let Ok(pid) = text.trim().parse()
      {
        return pid;
      }
      assert!(tokio::time::Instant::now() < deadline, "the script did not write {}", path.display());
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn kill_tree_ends_the_group_and_a_descendant_that_left_it() {
    let dir = TempDir::new().expect("temporary directory exists");
    let script = dir.path().join("tree.sh");
    // A background child stays in the group. A `setsid` child moves to a session of its own. Both outlive the shell.
    fs::write(&script, "sleep 600 & echo $! > \"$0.group\"\nsetsid sleep 600 & echo $! > \"$0.session\"\nwait\n")
      .expect("the script writes");
    let mut root = tokio::process::Command::new("/bin/sh")
      .arg(&script)
      .process_group(0)
      .stdin(std::process::Stdio::null())
      .stdout(std::process::Stdio::null())
      .stderr(std::process::Stdio::null())
      .spawn()
      .expect("the shell starts");
    let root_pid = root.id().expect("a child not yet waited for has a pid");
    let group_pid = pid_in(&dir.path().join("tree.sh.group")).await;
    let session_pid = pid_in(&dir.path().join("tree.sh.session")).await;
    assert!(is_running(group_pid) && is_running(session_pid), "both children run before the kill");

    kill_tree(root_pid).expect("the tree is killed");
    root.wait().await.expect("the shell is reaped");
    for pid in [group_pid, session_pid] {
      let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
      while is_running(pid) {
        assert!(tokio::time::Instant::now() < deadline, "process {pid} survived the kill");
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    }
  }

  #[test]
  fn a_read_error_marks_a_process_gone_only_for_a_missing_entry_or_esrch() {
    assert!(is_gone(&io::Error::from_raw_os_error(libc::ESRCH)), "ESRCH means the process exited");
    assert!(is_gone(&io::Error::from(io::ErrorKind::NotFound)), "a missing entry means the process was reaped");
    assert!(!is_gone(&io::Error::from_raw_os_error(libc::EACCES)), "a denied read is a failure");
    assert!(!is_gone(&io::Error::from_raw_os_error(libc::EIO)), "an I/O error is a failure");
    assert!(!is_gone(&io::Error::from(io::ErrorKind::PermissionDenied)), "a permission error is a failure");
  }
}
