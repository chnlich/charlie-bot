//! A line boundary of a log that a later read can check and continue from, and the read that tolerates a cut-back log.

use std::fs::{File, Metadata};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use charliebot_core::timefmt;

use crate::{StoreResult, path_error};

/// The bytes before an anchor's end that a later read compares.
const ANCHOR_BYTES: u64 = 128;

/// Fill `bytes` from `offset` and return how many of them the file holds. A failed append is cut back while readers
/// run, so a length taken before this read can be past the file's end.
pub(crate) fn read_up_to(
  file: &File,
  bytes: &mut [u8],
  offset: u64,
  path: &Path,
) -> StoreResult<usize> {
  let mut held = 0;
  while held < bytes.len() {
    let read = file
      .read_at(&mut bytes[held..], offset + held as u64)
      .map_err(|error| path_error(path, error))?;
    if read == 0 {
      break;
    }
    held += read;
  }
  Ok(held)
}

/// A line boundary of one log file: the file's inode, the boundary's byte offset and the bytes right before it.
///
/// Writers of a live log only append, cut a failed append back or replace the file. A replaced file has another inode,
/// and a cut followed by other appends changes the bytes before the boundary.
#[derive(Clone, Debug)]
pub(crate) struct Anchor {
  inode: u64,
  mtime_ns: i128,
  pub(crate) end: u64,
  tail: Vec<u8>,
}

impl Anchor {
  /// The anchor at `end`, which must be 0 or follow a `\n`. `None` when the file was cut back before `end`.
  pub(crate) fn at(
    file: &File,
    metadata: &Metadata,
    end: u64,
    path: &Path,
  ) -> StoreResult<Option<Self>> {
    Ok(window(file, end, path)?.map(|tail| Self {
      inode: metadata.ino(),
      mtime_ns: mtime_ns(metadata),
      end,
      tail,
    }))
  }

  /// Whether the file's identity says that nothing was written since the read that made this boundary its end.
  pub(crate) fn is_whole(&self, metadata: &Metadata) -> bool {
    metadata.ino() == self.inode
      && metadata.len() == self.end
      && mtime_ns(metadata) == self.mtime_ns
  }

  /// Whether the open `file` still holds the log up to this boundary.
  pub(crate) fn holds(&self, file: &File, metadata: &Metadata, path: &Path) -> StoreResult<bool> {
    Ok(
      metadata.ino() == self.inode
        && metadata.len() >= self.end
        && window(file, self.end, path)?.is_some_and(|tail| tail == self.tail),
    )
  }
}

fn mtime_ns(metadata: &Metadata) -> i128 {
  timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec())
}

/// The bytes before `end`, or `None` when the file ends before it.
fn window(file: &File, end: u64, path: &Path) -> StoreResult<Option<Vec<u8>>> {
  let start = end.saturating_sub(ANCHOR_BYTES);
  let mut bytes = vec![0; (end - start) as usize];
  let held = read_up_to(file, &mut bytes, start, path)?;
  Ok((held == bytes.len()).then_some(bytes))
}
