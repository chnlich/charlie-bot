//! The tree scan a candidate passes through, and the age line a tree must cross. A tree's age is the newest
//! modification time of any entry in it, so one changed file renews the whole tree.

use std::fs::Metadata;
use std::io;
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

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
  /// The tree's inodes, which give the bytes a removal of the tree frees once the run's earlier removals are counted.
  pub(crate) tree: TreeInodes,
}

impl TreeScan {
  /// Walks the tree at `path`, or returns `None` when its root vanished before the walk reached it. An entry that
  /// vanishes during the walk is gone and contributes nothing. Any other read failure is an error for the whole run.
  pub(crate) fn of(path: &Path) -> Result<Option<Self>> {
    let mut newest: Option<i128> = None;
    let mut has_socket = false;
    let mut has_fifo = false;
    let mut tree = TreeInodes::default();
    for entry in WalkDir::new(path) {
      let entry = match entry {
        Ok(entry) => entry,
        Err(error) if error.io_error().is_some_and(is_gone) => continue,
        Err(error) => {
          return Err(error).with_context(|| format!("walking {}", path.display()));
        }
      };
      let metadata = match entry.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.io_error().is_some_and(is_gone) => continue,
        Err(error) => {
          return Err(error).with_context(|| format!("inspecting {}", entry.path().display()));
        }
      };
      newest =
        Some(newest.map_or(mtime_nanos(&metadata), |newest| newest.max(mtime_nanos(&metadata))));
      has_socket |= metadata.file_type().is_socket();
      has_fifo |= metadata.file_type().is_fifo();
      tree.record(&metadata);
    }
    Ok(newest.map(|newest_nanos| {
      let bytes = tree.listed_bytes();
      TreeScan { newest_nanos, bytes, has_socket, has_fifo, tree }
    }))
  }

  /// Whether any entry is a socket or named pipe.
  pub(crate) fn has_ipc_entry(&self) -> bool {
    self.has_socket || self.has_fifo
  }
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
