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
  /// Walks the tree at `path`, or returns `None` when the tree changed under the walk: its root vanished before
  /// the walk reached it, or an entry vanished after the walk listed it. A tree whose entry vanishes has no settled
  /// age, since the vanished entry may be the newest, so no caller may select it in that run. Any other read failure
  /// is an error for the whole run.
  pub(crate) fn of(path: &Path) -> Result<Option<Self>> {
    let mut newest: Option<i128> = None;
    let mut has_socket = false;
    let mut has_fifo = false;
    let mut dir_owners = BTreeSet::new();
    let mut tree = TreeInodes::default();
    for entry in WalkDir::new(path) {
      let entry = match entry {
        Ok(entry) => entry,
        Err(error) if error.io_error().is_some_and(is_gone) => return Ok(None),
        Err(error) => {
          return Err(error).with_context(|| format!("walking {}", path.display()));
        }
      };
      #[cfg(test)]
      vanish_if_armed(entry.path());
      let metadata = match entry.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.io_error().is_some_and(is_gone) => return Ok(None),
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
    Ok(newest.map(|newest_nanos| {
      let bytes = tree.listed_bytes();
      TreeScan { newest_nanos, bytes, has_socket, has_fifo, dir_owners, tree }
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

/// Whether a read error says the entry no longer exists.
pub(super) fn is_gone(error: &io::Error) -> bool {
  error.kind() == ErrorKind::NotFound
}

/// One step of a walk: the entry it yields, or `None` when the entry vanished after the walk listed it. Any other walk
/// error fails the run.
pub(super) fn walked(entry: walkdir::Result<DirEntry>) -> Result<Option<DirEntry>> {
  match entry {
    Ok(entry) => Ok(Some(entry)),
    Err(error) if error.io_error().is_some_and(is_gone) => Ok(None),
    Err(error) => Err(error).context("walking a standing class tree"),
  }
}

/// The entry's own metadata, which describes a symbolic link rather than its target, or `None` when the entry vanished
/// after the walk listed it.
pub(super) fn own_metadata(entry: &DirEntry) -> Result<Option<Metadata>> {
  match entry.metadata() {
    Ok(metadata) => Ok(Some(metadata)),
    Err(error) if error.io_error().is_some_and(is_gone) => Ok(None),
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
