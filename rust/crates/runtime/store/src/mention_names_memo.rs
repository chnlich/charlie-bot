//! The process memory of the mention-name lookups. A leaf module: `store` holds the memo and `mention_names` fills it.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::path::PathBuf;

/// The finished lookups, so a later page answer reads only what it has not searched.
#[derive(Default)]
pub(crate) struct MentionNamesMemo {
  /// Each live log's lookup, keyed by the file and `<platform>:<user id>`.
  pub(crate) live: HashMap<(PathBuf, String), LiveLookup>,
  /// Each archive file's answer, keyed by the file, its size and `<platform>:<user id>`.
  pub(crate) archives: HashMap<(PathBuf, u64, String), Option<String>>,
}

/// What one lookup learned from the whole lines of a live log, up to byte `end`.
#[derive(Clone)]
pub(crate) struct LiveLookup {
  inode: u64,
  pub(crate) end: usize,
  /// Where the last of those lines starts, and its hash. A log that still holds that line there was only appended to:
  /// a recycle drops lines from the front, and a failed sync cuts them from the back.
  last_line_start: usize,
  last_line_hash: u64,
  pub(crate) name: Option<String>,
}

impl LiveLookup {
  /// The record of a lookup that has searched `bytes`. An unterminated last line is left for the next lookup.
  pub(crate) fn new(inode: u64, bytes: &[u8], name: Option<String>) -> Self {
    let end = memchr::memrchr(b'\n', bytes).map_or(0, |newline| newline + 1);
    let last_line_start =
      memchr::memrchr(b'\n', &bytes[..end.saturating_sub(1)]).map_or(0, |newline| newline + 1);
    let last_line_hash = hash_bytes(&bytes[last_line_start..end]);
    Self { inode, end, last_line_start, last_line_hash, name }
  }

  pub(crate) fn still_holds(&self, inode: u64, bytes: &[u8]) -> bool {
    self.inode == inode
      && bytes
        .get(self.last_line_start..self.end)
        .is_some_and(|line| hash_bytes(line) == self.last_line_hash)
  }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
  let mut hasher = DefaultHasher::new();
  hasher.write(bytes);
  hasher.finish()
}
