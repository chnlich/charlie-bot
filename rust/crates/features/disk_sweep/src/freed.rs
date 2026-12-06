//! The bytes a removal frees. A file's allocated blocks return to the disk only when its last hard link goes, so a
//! removal frees the blocks of each inode whose every link it removes, and no others. A tree's *listed bytes* are the
//! blocks of the inodes whose every link lies in that tree: what removing the tree alone frees. `TreeInodes` holds one
//! tree's inodes with the links it holds, and gives its listed bytes. `Ledger` holds the removals of one run in the
//! order they happen, and gives the bytes each removal frees. Standing classes and task worktrees both measure through
//! this module.

use std::collections::HashMap;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;

/// An inode's identity: its device and its number.
type InodeKey = (u64, u64);

/// One inode of a tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Inode {
  /// The links that must all go before the blocks are freed: the link count on disk. A directory has one, since no user
  /// can hard-link a directory, and its `.` and `..` entries go with its tree.
  links: u64,
  /// The entries of the tree that name this inode.
  held: u64,
  /// The allocated bytes of the inode.
  bytes: u64,
}

/// The inodes of one tree, each with the links the tree holds.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct TreeInodes {
  inodes: HashMap<InodeKey, Inode>,
}

impl TreeInodes {
  /// Counts one entry of the tree. Each entry is one link of its inode, so an inode with several names in the tree is
  /// counted once for its blocks.
  pub(crate) fn record(&mut self, metadata: &Metadata) {
    let links = if metadata.is_dir() { 1 } else { metadata.nlink() };
    let inode = self.inodes.entry((metadata.dev(), metadata.ino())).or_insert(Inode {
      links,
      held: 0,
      bytes: metadata.blocks() * 512,
    });
    inode.held += 1;
  }

  /// The allocated bytes of the inodes whose every link lies in this tree: what removing the tree alone frees.
  pub(crate) fn listed_bytes(&self) -> u64 {
    self.inodes.values().filter(|inode| inode.held >= inode.links).map(|inode| inode.bytes).sum()
  }
}

/// The removals of one run, in the order they happen. A run starts with an empty ledger.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
  /// The links each inode has left on disk, set by the first removal that holds the inode.
  remaining: HashMap<InodeKey, u64>,
}

impl Ledger {
  /// Records that `tree` was removed, and returns the bytes the removal freed: the blocks of each inode whose last link
  /// it removed. An inode with a link left in a tree the run has not removed is not freed.
  pub(crate) fn remove(&mut self, tree: &TreeInodes) -> u64 {
    let mut freed = 0;
    for (key, inode) in &tree.inodes {
      let remaining = self.remaining.entry(*key).or_insert(inode.links);
      if *remaining == 0 {
        continue;
      }
      *remaining = remaining.saturating_sub(inode.held);
      if *remaining == 0 {
        freed += inode.bytes;
      }
    }
    freed
  }
}
