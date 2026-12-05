//! Bounded stat-signature memos for the store's disk read paths.

use std::fs::{self, File};
use std::hash::Hash;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use charliebot_core::memo::BoundedMemo;
use charliebot_core::timefmt;

use crate::{StoreError, StoreResult};

/// The memo signature shared by the NDJSON, archive, and trigger readers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileSignature {
  pub(crate) mtime_ns: i128,
  pub(crate) size: u64,
}

impl FileSignature {
  pub(crate) fn from_metadata(metadata: &std::fs::Metadata) -> Self {
    Self { mtime_ns: timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()), size: metadata.size() }
  }
}

pub(crate) fn file_signature(path: &Path) -> StoreResult<Option<(fs::Metadata, FileSignature)>> {
  match fs::metadata(path) {
    Ok(metadata) => Ok(Some((metadata.clone(), FileSignature::from_metadata(&metadata)))),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(StoreError::new(format!("{}: {error}", path.display()))),
  }
}

/// Whether the byte before `size` in `path` ends a line, or the file holds nothing yet.
pub(crate) fn ends_with_newline(path: &Path, size: u64) -> StoreResult<bool> {
  if size == 0 {
    return Ok(true);
  }
  let mut file = File::open(path).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  file.seek(SeekFrom::Start(size - 1)).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  let mut last = [0u8; 1];
  file.read_exact(&mut last).map_err(|error| StoreError::new(format!("{}: {error}", path.display())))?;
  Ok(last[0] == b'\n')
}

/// A bounded LRU whose entries are served only while `(mtime_ns, size)` still matches.
pub(crate) struct StatSignatureMemo<K, V> {
  entries: BoundedMemo<K, (FileSignature, V)>,
}

impl<K, V> StatSignatureMemo<K, V>
where
  K: Clone + Eq + Hash,
  V: Clone,
{
  pub(crate) fn new(limit: usize) -> Self {
    Self { entries: BoundedMemo::new(limit) }
  }

  pub(crate) fn fresh(&mut self, key: &K, signature: FileSignature) -> Option<V> {
    let (stored_signature, value) = self.entries.get(key)?;
    (stored_signature == signature).then_some(value)
  }

  /// The memo's entry for `key`, whatever signature it was recorded at. A caller that moved the file itself can carry
  /// the value forward to the signature the move makes.
  pub(crate) fn held(&mut self, key: &K) -> Option<(FileSignature, V)> {
    self.entries.get(key)
  }

  pub(crate) fn record(&mut self, key: K, signature: FileSignature, value: V) {
    self.entries.store(key, (signature, value));
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bounded_memo_touches_hits_and_evicts_the_oldest_entry() {
    let mut memo = BoundedMemo::new(2);
    memo.store("a", 1);
    memo.store("b", 2);
    assert_eq!(memo.get(&"a"), Some(1));
    memo.store("c", 3);
    assert_eq!(memo.get(&"a"), Some(1));
    assert_eq!(memo.get(&"b"), None);
    assert_eq!(memo.get(&"c"), Some(3));

    for _ in 0..1000 {
      assert_eq!(memo.get(&"a"), Some(1));
      memo.store("c", 3);
    }
    assert_eq!(memo.len(), 2);
    assert_eq!(memo.get(&"a"), Some(1));
  }
}
