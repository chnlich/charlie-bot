//! Keeps the matches of typed history scans in memory, so a repeat of a scan reads only what an append added. A
//! session's history reaches hundreds of megabytes, its archives do not change and its live log only grows.
//!
//! A kept scan holds while its file has the same inode, has not shrunk, and still holds the bytes that ended the covered
//! prefix. Any other file is scanned whole again. The memo keeps at most [`MAX_TOTAL_BYTES`] of matched lines.

use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use lru::LruCache;

use crate::file_scan::{FileMatches, open_fact_file, scan_bytes};
use crate::lock::lock;
use crate::{ChatEvent, StoreError, StoreResult};

/// The switch of the memo.
const ENABLE_SCAN_MEMO: bool = true;
/// The most matched-line bytes one kept scan holds. A larger result is scanned again each time.
const MAX_ENTRY_BYTES: usize = 16 << 20;
/// The most matched-line bytes all kept scans hold together; past it the least recently used go.
const MAX_TOTAL_BYTES: usize = 128 << 20;
/// The bytes before the end of a covered prefix that a later scan compares.
const TAIL_BYTES: usize = 128;

/// The condition a matched event must pass beside its type.
pub type FactFilter = fn(&ChatEvent) -> bool;

#[derive(Clone, Eq, Hash, PartialEq)]
struct Key {
  path: PathBuf,
  types: Vec<String>,
  filter: usize,
}

/// The scan of one file's whole lines up to `covered` bytes.
struct Kept {
  inode: u64,
  covered: usize,
  tail: Vec<u8>,
  scan: FileMatches,
}

impl Kept {
  fn holds_for(&self, inode: u64, bytes: &[u8]) -> bool {
    self.inode == inode
      && bytes.get(self.covered - self.tail.len()..self.covered) == Some(self.tail.as_slice())
  }
}

struct Entries {
  kept: LruCache<Key, Arc<Kept>>,
  total_bytes: usize,
}

pub(crate) struct ScanMemo(Mutex<Entries>);

impl Default for ScanMemo {
  fn default() -> Self {
    let kept = LruCache::new(NonZeroUsize::new(1024).expect("the entry bound is not zero"));
    Self(Mutex::new(Entries { kept, total_bytes: 0 }))
  }
}

impl ScanMemo {
  /// The events of the file at `path` whose type is one of `types` and that pass `filter`, each with its line position
  /// among the file's nonblank lines.
  pub(crate) fn scan(
    &self,
    path: &Path,
    types: &[&str],
    filter: FactFilter,
  ) -> StoreResult<FileMatches> {
    let inode = match std::fs::metadata(path) {
      Ok(metadata) => metadata.ino(),
      Err(error) if error.kind() == ErrorKind::NotFound => {
        return Ok(FileMatches::default());
      }
      Err(error) => return Err::<_, StoreError>(crate::path_error(path, error)),
    };
    let Some(bytes) = open_fact_file(path)? else {
      return Ok(FileMatches::default());
    };
    let scan_range = |from: usize, to: usize| {
      scan_bytes(&bytes, from as u64, to as u64, None, Some(types), None, filter)
    };
    if !ENABLE_SCAN_MEMO {
      return scan_range(0, bytes.len());
    }
    let key = Key {
      path: path.to_path_buf(),
      types: types.iter().map(|kind| kind.to_string()).collect(),
      filter: filter as usize,
    };
    let kept = lock(&self.0, "scan memo mutex")
      .kept
      .get(&key)
      .filter(|kept| kept.holds_for(inode, &bytes))
      .map(Arc::clone);
    let from = kept.as_ref().map_or(0, |kept| kept.covered);
    // Only whole lines are kept: an unterminated last line may still be growing.
    let covered = memchr::memrchr(b'\n', &bytes[from..]).map_or(from, |at| from + at + 1);
    let mut scan = kept.as_ref().map(|kept| kept.scan.clone()).unwrap_or_default();
    if covered > from {
      scan.extend(scan_range(from, covered)?);
      if scan.matched_bytes <= MAX_ENTRY_BYTES {
        self.keep(
          key,
          Kept {
            inode,
            covered,
            tail: bytes[covered.saturating_sub(TAIL_BYTES)..covered].to_vec(),
            scan: scan.clone(),
          },
        );
      }
    }
    if covered < bytes.len() {
      scan.extend(scan_range(covered, bytes.len())?);
    }
    Ok(scan)
  }

  fn keep(&self, key: Key, kept: Kept) {
    let mut entries = lock(&self.0, "scan memo mutex");
    entries.total_bytes += kept.scan.matched_bytes;
    if let Some((_, old)) = entries.kept.push(key, Arc::new(kept)) {
      entries.total_bytes -= old.scan.matched_bytes;
    }
    while entries.total_bytes > MAX_TOTAL_BYTES {
      let Some((_, old)) = entries.kept.pop_lru() else { break };
      entries.total_bytes -= old.scan.matched_bytes;
    }
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::io::Write;

  use super::*;

  fn ids(scan: &FileMatches) -> Vec<(usize, String)> {
    scan
      .matches
      .iter()
      .map(|(line, event)| {
        (*line, event.get("id").and_then(crate::ChatEvent::as_str).unwrap().to_string())
      })
      .collect()
  }

  #[test]
  fn a_repeated_scan_follows_appends_and_replacements() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log.jsonl");
    let memo = ScanMemo::default();
    let scan = || memo.scan(&path, &["a"], |_| true).unwrap();
    let line = |id: &str, kind: &str| format!("{{\"type\":\"{kind}\",\"id\":\"{id}\"}}\n");

    fs::write(&path, line("1", "a") + &line("2", "b")).unwrap();
    assert_eq!(ids(&scan()), [(0, "1".into())]);
    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
    write!(log, "{}{}", line("3", "a"), line("4", "a").trim_end()).unwrap();
    assert_eq!(ids(&scan()), [(0, "1".into()), (2, "3".into()), (3, "4".into())]);
    writeln!(log).unwrap();
    assert_eq!(ids(&scan()), [(0, "1".into()), (2, "3".into()), (3, "4".into())]);

    let next = dir.path().join("next");
    fs::write(&next, line("5", "a").repeat(9)).unwrap();
    fs::rename(&next, &path).unwrap();
    assert_eq!(scan().matches.len(), 9);
    assert_eq!(scan().event_lines, 9);
  }
}
