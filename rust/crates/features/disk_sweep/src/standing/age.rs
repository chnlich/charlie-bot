//! The tree scan a candidate passes through, and the age line a tree must cross. A tree's age is the newest
//! modification time of any entry in it, so one changed file renews the whole tree.

#[cfg(test)]
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::Metadata;
use std::io;
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use walkdir::{DirEntry, WalkDir};

use crate::freed::TreeInodes;

/// The outcome of a walk of a candidate's tree. Only `Tree` may be selected or removed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Scan {
  Tree(TreeScan),
  /// The tree changed under the walk: its root vanished before the walk reached it, or an entry vanished after the
  /// walk listed it. It has no settled age, since the vanished entry may be the newest.
  Changed,
  /// The kernel refused the read of an entry, so the tree's age, sockets, pipes and directory owners are unknown.
  Unreadable,
}

/// One read inside a walk that goes on past an entry it cannot have.
pub(super) enum Step<T> {
  Read(T),
  /// The entry vanished after the walk listed it.
  Gone,
  /// The kernel refused the read (`PermissionDenied`).
  Unreadable,
}

/// What one walk of a candidate's tree finds. The walk does not follow symbolic links.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TreeScan {
  /// The newest modification time of any entry, in nanoseconds since the Unix epoch.
  pub(crate) newest_nanos: i128,
  /// The listed bytes of the tree: the allocated blocks of each inode whose every link lies in the tree.
  pub(crate) bytes: u64,
  /// Whether any entry is a socket, listening or not.
  pub(crate) has_socket: bool,
  /// Whether any entry is a named pipe.
  pub(crate) has_fifo: bool,
  /// The user ids that own the tree's directories, the root included.
  dir_owners: BTreeSet<u32>,
  /// The tree's inodes, which give the bytes a removal of the tree frees once the run's earlier removals are counted.
  pub(crate) tree: TreeInodes,
}

impl TreeScan {
  /// Walks the tree at `path` without changing it. A read failure other than a vanished or refused entry is an error
  /// for the whole run.
  pub(crate) fn of(path: &Path) -> Result<Scan> {
    let mut newest: Option<i128> = None;
    let mut has_socket = false;
    let mut has_fifo = false;
    let mut dir_owners = BTreeSet::new();
    let mut tree = TreeInodes::default();
    for entry in WalkDir::new(path) {
      let entry = match entry {
        Ok(entry) => entry,
        Err(error) if error.io_error().is_some_and(is_gone) => return Ok(Scan::Changed),
        Err(error) if error.io_error().is_some_and(is_unreadable) => return Ok(Scan::Unreadable),
        Err(error) => {
          return Err(error).with_context(|| format!("walking {}", path.display()));
        }
      };
      #[cfg(test)]
      vanish_if_armed(entry.path());
      let metadata = match entry.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.io_error().is_some_and(is_gone) => return Ok(Scan::Changed),
        Err(error) if error.io_error().is_some_and(is_unreadable) => return Ok(Scan::Unreadable),
        Err(error) => {
          return Err(error).with_context(|| format!("inspecting {}", entry.path().display()));
        }
      };
      newest =
        Some(newest.map_or(mtime_nanos(&metadata), |newest| newest.max(mtime_nanos(&metadata))));
      has_socket |= metadata.file_type().is_socket();
      has_fifo |= metadata.file_type().is_fifo();
      if metadata.is_dir() {
        dir_owners.insert(metadata.uid());
      }
      tree.record(&metadata);
    }
    Ok(newest.map_or(Scan::Changed, |newest_nanos| {
      let bytes = tree.listed_bytes();
      Scan::Tree(TreeScan { newest_nanos, bytes, has_socket, has_fifo, dir_owners, tree })
    }))
  }

  /// Whether any entry is a socket or named pipe.
  pub(crate) fn has_ipc_entry(&self) -> bool {
    self.has_socket || self.has_fifo
  }

  /// Whether a directory of the tree belongs to a user other than `uid`.
  pub(crate) fn has_dir_not_owned_by(&self, uid: u32) -> bool {
    self.dir_owners.iter().any(|owner| *owner != uid)
  }
}

#[cfg(test)]
thread_local! {
  /// The path a test armed to vanish: the listing or read that reaches it removes it before inspecting it, so the entry
  /// vanishes after the look, as git maintenance can make it.
  pub(crate) static VANISH_WHEN_LISTED: RefCell<Option<PathBuf>> =
    const { RefCell::new(None) };
}

/// Removes the entry at `path` when a test armed it, a directory with its contents, and disarms it with the removal.
#[cfg(test)]
pub(super) fn vanish_if_armed(path: &Path) {
  VANISH_WHEN_LISTED.with(|armed| {
    let armed_here = armed.borrow().as_deref() == Some(path);
    if armed_here {
      armed.borrow_mut().take();
      let is_dir = std::fs::symlink_metadata(path).expect("reading the armed entry").is_dir();
      if is_dir {
        std::fs::remove_dir_all(path).expect("removing the armed directory");
      } else {
        std::fs::remove_file(path).expect("removing the armed entry");
      }
    }
  });
}

/// Whether a tree whose newest entry changed at `newest_nanos` has been unchanged for longer than `hours` at `now`.
pub(super) fn unchanged_longer_than(now: DateTime<Utc>, hours: u64, newest_nanos: i128) -> bool {
  now_nanos(now) - newest_nanos > i128::from(hours) * 3_600 * NANOS_PER_SECOND
}

/// Whether a tree passes the age line: it holds no socket or pipe, and nothing in it changed for `hours` at `now`.
pub(super) fn is_idle_tree(scan: &TreeScan, now: DateTime<Utc>, hours: u64) -> bool {
  !scan.has_ipc_entry() && unchanged_longer_than(now, hours, scan.newest_nanos)
}

/// Whether a read error says the entry no longer exists.
pub(super) fn is_gone(error: &io::Error) -> bool {
  error.kind() == ErrorKind::NotFound
}

/// Whether a read error says the kernel refused the read.
pub(super) fn is_unreadable(error: &io::Error) -> bool {
  error.kind() == ErrorKind::PermissionDenied
}

/// One step of a walk: the entry it yields, or why there is none. Any other walk error fails the run.
pub(super) fn walked(entry: walkdir::Result<DirEntry>) -> Result<Step<DirEntry>> {
  match entry {
    Ok(entry) => Ok(Step::Read(entry)),
    Err(error) if error.io_error().is_some_and(is_gone) => Ok(Step::Gone),
    Err(error) if error.io_error().is_some_and(is_unreadable) => Ok(Step::Unreadable),
    Err(error) => Err(error).context("walking a standing class tree"),
  }
}

/// The entry's own metadata, which describes a symbolic link rather than its target.
pub(super) fn own_metadata(entry: &DirEntry) -> Result<Step<Metadata>> {
  match entry.metadata() {
    Ok(metadata) => Ok(Step::Read(metadata)),
    Err(error) if error.io_error().is_some_and(is_gone) => Ok(Step::Gone),
    Err(error) if error.io_error().is_some_and(is_unreadable) => Ok(Step::Unreadable),
    Err(error) => Err(error).with_context(|| format!("inspecting {}", entry.path().display())),
  }
}

const NANOS_PER_SECOND: i128 = 1_000_000_000;

fn now_nanos(now: DateTime<Utc>) -> i128 {
  i128::from(now.timestamp()) * NANOS_PER_SECOND + i128::from(now.timestamp_subsec_nanos())
}

/// The modification time of an entry, in nanoseconds since the Unix epoch.
pub(super) fn mtime_nanos(metadata: &Metadata) -> i128 {
  i128::from(metadata.mtime()) * NANOS_PER_SECOND + i128::from(metadata.mtime_nsec())
}
