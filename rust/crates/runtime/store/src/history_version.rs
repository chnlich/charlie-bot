//! The disk identity of a chat history snapshot.

use crate::event_types::FileIdentity;

/// A chat history's on-disk identity, used to validate work done outside the control lock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatHistoryVersion {
  pub(crate) live: Option<FileIdentity>,
  pub(crate) archive_offset: usize,
  pub(crate) archives: Vec<ArchiveIdentity>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ArchiveIdentity {
  pub(crate) name: String,
  pub(crate) device: u64,
  pub(crate) inode: u64,
  pub(crate) size: u64,
  pub(crate) mtime_seconds: i64,
  pub(crate) mtime_nanoseconds: i64,
}
