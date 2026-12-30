//! Which tasks hold a store's control lock, and the report of a disk wait by one of them.
//!
//! Every send, session move and agent start waits for that lock, so a holder that waits for an fsync, or for the flush
//! that a plain rename onto an existing file starts, makes all of them wait for the disk. The store records each holder
//! here ([`ControlHold`]), and the writers of this crate ask ([`check_disk_wait`], [`rename`]).
//!
//! A holder is a tokio task, or the thread for code that no task runs. A section that a holder runs through
//! `off_worker` keeps the task, so it is seen. A `spawn_blocking` closure is a task of its own, so a write that a holder
//! hands to one is not seen.

use std::io;
use std::panic::Location;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::thread::{self, ThreadId};

use nix::errno::Errno;
use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
use tokio::task::Id;

use crate::logging::STORE_LOG_TARGET;

/// The task that holds a lock, or the thread for code that no task runs.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Owner {
  Task(Id),
  Thread(ThreadId),
}

impl Owner {
  pub fn current() -> Self {
    tokio::task::try_id().map_or_else(|| Self::Thread(thread::current().id()), Self::Task)
  }
}

/// A source position: the one that took a lock, or the one that waits.
pub type Position = &'static Location<'static>;

/// One entry for each held control lock: its owner and the position that took it.
static HOLDERS: Mutex<Vec<(Owner, Position)>> = Mutex::new(Vec::new());

fn holders() -> MutexGuard<'static, Vec<(Owner, Position)>> {
  HOLDERS.lock().expect("the control holder mutex is not poisoned")
}

/// Where the current owner took a control lock, or `None` when it holds none.
fn held() -> Option<Position> {
  let current = Owner::current();
  holders().iter().find(|(owner, _)| *owner == current).map(|(_, taken_at)| *taken_at)
}

/// Records that the current task holds a control lock until this drops, on whichever task it drops.
pub struct ControlHold(Owner, Position);

impl ControlHold {
  /// `taken_at` is the position that took the lock, which a report names.
  pub fn enter(taken_at: Position) -> Self {
    let owner = Owner::current();
    holders().push((owner, taken_at));
    Self(owner, taken_at)
  }
}

impl Drop for ControlHold {
  fn drop(&mut self) {
    let mut holders = holders();
    let at = holders
      .iter()
      .position(|(owner, taken_at)| *owner == self.0 && std::ptr::eq(*taken_at, self.1))
      .expect("a held control lock is listed");
    holders.swap_remove(at);
  }
}

/// Report a wait for the disk by a task that holds the control lock. A holder releases the lock first
/// (`ControlGuard::release` waits once the lock is free). The operation goes on in a release build. The report names
/// the caller as the position that waits; the writers of this crate pass that on to their own callers.
#[track_caller]
pub fn check_disk_wait() {
  check_disk_wait_at(Location::caller());
}

pub(crate) fn check_disk_wait_at(waits_at: Position) {
  if let Some(taken_at) = held() {
    tracing::error!(target: STORE_LOG_TARGET, %taken_at, %waits_at, "disk_wait_under_control_lock");
    debug_assert!(
      false,
      "waited for an fsync while holding the control lock taken at {taken_at}, waiting at {waits_at}"
    );
  }
}

/// Report a wait for a session's event lock or aggregator build lock by a task that holds the control lock. Another task
/// holds those across an fsync or a whole-log read, so every session would wait for it. A holder appends under the lock
/// and announces after `ControlGuard::release`.
#[track_caller]
pub fn check_session_lock_wait() {
  if let Some(taken_at) = held() {
    let waits_at = Location::caller();
    tracing::error!(target: STORE_LOG_TARGET, %taken_at, %waits_at, "session_lock_wait_under_control_lock");
    debug_assert!(
      false,
      "waited for a session lock while holding the control lock taken at {taken_at}, waiting at {waits_at}"
    );
  }
}

/// `std::fs::rename`, which reports a holder of the control lock that replaces an existing target. A holder's rename
/// first asks the kernel to refuse an existing target, so the check costs no further disk call unless it reports.
pub(crate) fn rename(from: &Path, to: &Path, waits_at: Position) -> io::Result<()> {
  if held().is_some() {
    match renameat2(AT_FDCWD, from, AT_FDCWD, to, RenameFlags::RENAME_NOREPLACE) {
      Ok(()) => return Ok(()),
      Err(Errno::EEXIST) => check_disk_wait_at(waits_at),
      // A file system without the flag cannot tell a new target from an existing one without a further call.
      Err(Errno::EINVAL | Errno::ENOSYS | Errno::EOPNOTSUPP) => {}
      Err(errno) => return Err(errno.into()),
    }
  }
  std::fs::rename(from, to)
}
