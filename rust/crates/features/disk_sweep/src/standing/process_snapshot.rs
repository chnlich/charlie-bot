//! The process table as the delete stage sees it. A read scans every process, so one read serves every path checked
//! within `REFRESH_INTERVAL` of it; the first check after that reads again. A process that opens a path after a read is
//! seen by the next one.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::process::{HeldPaths, UnreadableProcesses};
use crate::realpath_memo::RealpathMemo;

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

pub(super) struct ProcessSnapshot<'a> {
  proc_root: &'a Path,
  memo: &'a RealpathMemo,
  /// The last read and the time it was asked for; `None` before the first check.
  read: Option<(Instant, HeldPaths)>,
}

impl<'a> ProcessSnapshot<'a> {
  pub(super) fn new(proc_root: &'a Path, memo: &'a RealpathMemo) -> Self {
    Self { proc_root, memo, read: None }
  }

  /// Whether a process holds `path` or a path under it, as of a read at most `REFRESH_INTERVAL` older than `now`. A
  /// read made here adds the processes it cannot inspect to `unreadable`; a failed read is an error.
  pub(super) fn holds(
    &mut self,
    path: &Path,
    now: Instant,
    unreadable: &mut UnreadableProcesses,
  ) -> Result<bool> {
    let current = match self.read.take() {
      Some((taken, held)) if now.duration_since(taken) < REFRESH_INTERVAL => (taken, held),
      _ => {
        let (held, unreadable_now) = HeldPaths::read(self.proc_root, self.memo)?;
        unreadable.extend(unreadable_now);
        (now, held)
      }
    };
    let (_, held) = self.read.insert(current);
    Ok(held.holds(&self.memo.resolve(path.as_os_str().as_bytes())))
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::symlink;

  use tempfile::tempdir;

  use super::*;

  #[test]
  fn a_read_serves_checks_until_the_refresh_interval_passes() {
    let base = tempdir().unwrap();
    let root = charliebot_core::paths::realpath(base.path());
    let proc_root = root.join("proc");
    let (early, late) = (root.join("early"), root.join("late"));
    let hold = |pid: &str, path: &Path| {
      let process = proc_root.join(pid);
      fs::create_dir_all(process.join("fd")).unwrap();
      symlink(path, process.join("fd").join("3")).unwrap();
      for link in ["cwd", "root", "exe"] {
        symlink(&proc_root, process.join(link)).unwrap();
      }
      fs::write(process.join("maps"), b"").unwrap();
      fs::write(process.join("cmdline"), b"").unwrap();
    };
    hold("1", &early);
    let memo = RealpathMemo::default();
    let mut snapshot = ProcessSnapshot::new(&proc_root, &memo);
    let mut unreadable = UnreadableProcesses::new();
    let start = Instant::now();
    assert!(snapshot.holds(&early, start, &mut unreadable).unwrap());
    hold("2", &late);
    let within = start + REFRESH_INTERVAL / 2;
    assert!(!snapshot.holds(&late, within, &mut unreadable).unwrap());
    assert!(snapshot.holds(&late, start + REFRESH_INTERVAL, &mut unreadable).unwrap());
  }
}
