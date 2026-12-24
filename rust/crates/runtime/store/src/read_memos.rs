//! Bounded stat-signature memos for the store's disk read paths.

use std::fs::{self, File, Metadata};
use std::hash::Hash;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use charliebot_core::memo::BoundedMemo;
use charliebot_core::timefmt;

use crate::StoreResult;
use crate::request_probe;

/// How far before a stat's clock reading an mtime must lie for its signature to be memoized. A kernel without
/// multigrain timestamps stamps every change made within one clock tick (1 to 10 ms) with the same mtime. Such a change
/// leaves (mtime, size) as it was, so a signature inside the window could hide a later change.
const SETTLED_MTIME_WINDOW_NS: i128 = 100_000_000;

/// The memo signature shared by the NDJSON, archive, and trigger readers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileSignature {
  pub(crate) mtime_ns: i128,
  pub(crate) size: u64,
}

impl FileSignature {
  pub(crate) fn from_metadata(metadata: &Metadata) -> Self {
    Self {
      mtime_ns: timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()),
      size: metadata.size(),
    }
  }

  /// Whether a memo may keep this signature, given `observed_ns`, the clock reading taken before the stat that
  /// produced it. A signature whose mtime is older than the window cannot be matched by a later change.
  pub(crate) fn is_settled(&self, observed_ns: i128) -> bool {
    self.mtime_ns <= observed_ns - SETTLED_MTIME_WINDOW_NS
  }
}

/// The wall clock in nanoseconds since the epoch, on the scale of [`FileSignature::mtime_ns`]. A caller reads it before
/// its stat, so the reading is never later than the stat it bounds.
pub(crate) fn clock_ns() -> i128 {
  #[cfg(test)]
  {
    if let Some(pinned) = pinned_clock::get() {
      return pinned;
    }
  }
  let since_epoch =
    SystemTime::now().duration_since(UNIX_EPOCH).expect("the wall clock is after the epoch");
  timefmt::file_time_ns(since_epoch.as_secs() as i64, i64::from(since_epoch.subsec_nanos()))
}

/// A test's pinned clock. While a thread holds a pin, its [`clock_ns`] returns the pinned reading, so a test picks the
/// clock tick that a stat after a write falls in. Without the pin, the outcome would depend on how long the thread
/// runs between the write and the stat.
#[cfg(test)]
pub(crate) mod pinned_clock {
  use std::cell::Cell;

  thread_local! {
    static PINNED_NS: Cell<Option<i128>> = const { Cell::new(None) };
  }

  /// Pins this thread's clock reading to `ns` until [`unpin`].
  pub(crate) fn pin(ns: i128) {
    PINNED_NS.with(|pinned| pinned.set(Some(ns)));
  }

  /// Returns this thread's clock to the wall clock.
  pub(crate) fn unpin() {
    PINNED_NS.with(|pinned| pinned.set(None));
  }

  pub(super) fn get() -> Option<i128> {
    PINNED_NS.with(Cell::get)
  }
}

pub(crate) fn file_signature(path: &Path) -> StoreResult<Option<(Metadata, FileSignature)>> {
  match fs::metadata(path) {
    Ok(metadata) => Ok(Some((metadata.clone(), FileSignature::from_metadata(&metadata)))),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(crate::path_error(path, error)),
  }
}

/// A stat's signature with the clock reading taken before the stat. A memo records the signature only when the reading
/// settles it (see [`StatSignatureMemo::record_settled`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StampedSignature {
  pub(crate) signature: FileSignature,
  pub(crate) observed_ns: i128,
}

/// [`file_signature`] with the clock read before the stat, so the reading is never later than the stat it bounds.
pub(crate) fn stamped_file_signature(
  path: &Path,
) -> StoreResult<Option<(Metadata, StampedSignature)>> {
  let observed_ns = clock_ns();
  Ok(
    file_signature(path)?
      .map(|(metadata, signature)| (metadata, StampedSignature { signature, observed_ns })),
  )
}

/// The stamped signature of `path`, with the clock read before the stat, for a caller that keeps its own error
/// handling.
pub(crate) fn stamped_signature_of(path: &Path) -> std::io::Result<StampedSignature> {
  let observed_ns = clock_ns();
  let metadata = fs::metadata(path)?;
  Ok(StampedSignature { signature: FileSignature::from_metadata(&metadata), observed_ns })
}

/// Whether the byte before `size` in `path` ends a line, or the file holds nothing yet.
pub(crate) fn ends_with_newline(path: &Path, size: u64) -> StoreResult<bool> {
  request_probe::page_timed(
    |probe| &mut probe.page_history_ms,
    || ends_with_newline_read(path, size),
  )
}

fn ends_with_newline_read(path: &Path, size: u64) -> StoreResult<bool> {
  if size == 0 {
    return Ok(true);
  }
  let mut file = File::open(path).map_err(|error| crate::path_error(path, error))?;
  file.seek(SeekFrom::Start(size - 1)).map_err(|error| crate::path_error(path, error))?;
  let mut last = [0u8; 1];
  file.read_exact(&mut last).map_err(|error| crate::path_error(path, error))?;
  Ok(last[0] == b'\n')
}

/// A bounded LRU whose entries are served only while `(mtime_ns, size)` still matches. An entry is recorded only for a
/// settled signature (see [`StatSignatureMemo::record_settled`]).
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

  /// Record `value` for the stamped signature only when that signature is settled at its clock reading. An unsettled
  /// signature is not kept, so the next read stats and reads again.
  pub(crate) fn record_settled(&mut self, key: K, stamp: StampedSignature, value: V) {
    if stamp.signature.is_settled(stamp.observed_ns) {
      self.record(key, stamp.signature, value);
    }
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
