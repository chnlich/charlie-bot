//! Whether something folded from a session's history still covers a prefix of the present one. A fact checkpoint and
//! the kept page links ([`crate::Store::linked_pages`]) hold a [`LogPrefix`], and [`LogPrefix::holds`] decides for both.

use std::path::Path;

use charliebot_core::text_repr::sha256_bytes_hex;

use crate::StoreResult;
use crate::event_types::FileIdentity;

/// The bytes at the end of a covered prefix whose digest is kept. [`LogPrefix::holds`] sees a rewrite that changes this
/// window, but not an in-place rewrite that grows the log and keeps it: writers of a live log only append, cut a failed
/// append back or replace the file.
pub(crate) const WINDOW_BYTES: usize = 4096;

/// One archive file a fold read, identified by the values a rename or append changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ArchiveMark {
  pub(crate) name: String,
  pub(crate) size: u64,
  pub(crate) mtime_ns: i128,
}

impl ArchiveMark {
  pub(crate) fn of(path: &Path) -> StoreResult<Option<Self>> {
    let Some(identity) = FileIdentity::read(path)? else { return Ok(None) };
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_string();
    Ok(Some(Self { name, size: identity.size(), mtime_ns: identity.mtime_ns }))
  }
}

/// The digest of the [`WINDOW_BYTES`] window that ends at `end` (or starts at 0 when that is shorter).
pub(crate) fn window_sha(bytes: &[u8], end: usize) -> String {
  let start = end.saturating_sub(WINDOW_BYTES);
  sha256_bytes_hex(&bytes[start..end])
}

/// A history that something was folded from: the archive, and the live log's first `offset` bytes.
pub(crate) struct LogPrefix {
  pub(crate) archived: usize,
  pub(crate) archive_marks: Vec<ArchiveMark>,
  pub(crate) offset: u64,
  pub(crate) tail_sha: String,
}

impl LogPrefix {
  /// The prefix of `offset` bytes whose last bytes are `window`, which begins at [`LogPrefix::window_start`].
  pub(crate) fn new(
    archived: usize,
    archive_marks: Vec<ArchiveMark>,
    offset: u64,
    window: &[u8],
  ) -> Self {
    Self { archived, archive_marks, offset, tail_sha: window_sha(window, window.len()) }
  }

  /// Where the digest window of a prefix of `offset` bytes begins.
  pub(crate) fn window_start(offset: u64) -> u64 {
    offset.saturating_sub(WINDOW_BYTES as u64)
  }

  /// Whether the archive is the one that was folded, a line ends at `offset` and the window keeps its digest. `window`
  /// is the present log's bytes from [`LogPrefix::window_start`] to `offset`.
  pub(crate) fn holds(
    &self,
    window: &[u8],
    archived: usize,
    archive_marks: &[ArchiveMark],
  ) -> bool {
    self.archived == archived
      && self.archive_marks == archive_marks
      && (self.offset == 0 || window.last() == Some(&b'\n'))
      && self.tail_sha == window_sha(window, window.len())
  }
}
