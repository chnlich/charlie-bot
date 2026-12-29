//! Chat event values and the live event-log identity shared by store readers.

use std::ffi::CStr;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::Arc;

use charliebot_core::timefmt;
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::fstatat;

use crate::StoreResult;
use crate::compact::CompactValue;

/// One parsed chat-log event: the compact interned-key form of its JSON.
pub type ChatEvent = CompactValue;

/// A reference counted parsed event shared by the live cache and task facts.
pub type SharedChatEvent = Arc<ChatEvent>;

/// The global index that a range or tail read stamped on `event`.
pub fn event_index_of(event: &ChatEvent) -> usize {
  let index = event.get(charliebot_core::event_types::EVENT_INDEX).and_then(CompactValue::as_u64);
  index.expect("a range or tail read stamps each event with its index") as usize
}

/// The event as its log line stores it, without the read-time `event_index` stamp an append's returned event
/// carries. Test comparisons against stored history read events through this form.
#[cfg(test)]
pub(crate) fn stored_form(event: &ChatEvent) -> ChatEvent {
  let mut event = event.clone();
  event.remove(charliebot_core::event_types::EVENT_INDEX);
  event
}

/// The identity of a live event log on disk: its inode, size and modification time.
/// An append moves the size, and a rewrite publishes a new inode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
  pub(crate) inode: u64,
  pub(crate) size: u64,
  pub(crate) mtime_ns: i128,
}

impl FileIdentity {
  /// The byte length the identity covers: the offset a walk of this file starts from.
  pub(crate) fn size(&self) -> u64 {
    self.size
  }

  /// The first `size` bytes of `bytes`, read after this identity was taken: the log's bytes at this identity, since an
  /// append only extends the log. `None` when the log holds fewer, which means it was truncated since.
  pub(crate) fn prefix_of<'a>(&self, bytes: &'a [u8]) -> Option<&'a [u8]> {
    bytes.get(..self.size as usize)
  }

  /// Whether the log now at `current` still holds the bytes that `captured` names. An append grows the file and keeps
  /// them. A rotation publishes a new inode, and a truncation shortens the file. The live log is only appended to or
  /// replaced whole, so a truncate-and-regrow in place does not occur.
  pub(crate) fn keeps_prefix_of(current: Option<Self>, captured: Option<Self>) -> bool {
    match (current, captured) {
      (None, None) => true,
      (Some(current), Some(captured)) => {
        current.inode == captured.inode && current.size >= captured.size
      }
      _ => false,
    }
  }

  /// The identity of the file at `path`, or None when no file is there.
  pub(crate) fn read(path: &Path) -> StoreResult<Option<Self>> {
    use std::os::unix::fs::MetadataExt;
    // The switch's prewarm paces its stats too: on a cold volume each one is a disk read.
    charliebot_core::read_pace::wait();
    match fs::metadata(path) {
      Ok(metadata) => Ok(Some(Self {
        inode: metadata.ino(),
        size: metadata.size(),
        mtime_ns: timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()),
      })),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
      Err(error) => Err(crate::path_error(path, error)),
    }
  }

  /// The identity of the file at `relative`, resolved below the open directory `dir`.
  ///
  /// The read is one `fstatat`. Anchoring it on a directory handle means a page's hundred identity reads walk only the
  /// session's own components, not the home's whole path. The caller builds the path once and keeps it, so a repeat
  /// validation pays no formatting.
  pub(crate) fn read_at_cstr(dir: &impl AsFd, relative: &CStr) -> StoreResult<Option<Self>> {
    match fstatat(dir, relative, AtFlags::empty()) {
      Ok(stat) => Ok(Some(Self {
        inode: stat.st_ino,
        size: stat.st_size as u64,
        mtime_ns: timefmt::file_time_ns(stat.st_mtime, stat.st_mtime_nsec),
      })),
      Err(Errno::ENOENT) => Ok(None),
      Err(error) => Err(crate::path_error(Path::new(relative.to_string_lossy().as_ref()), error)),
    }
  }
}
