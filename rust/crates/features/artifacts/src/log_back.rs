//! The end of a chat log that can hold answers about a page: a walk from the log's end back to lines written well
//! before the page changed. Appends are in time order, but not strictly: a line can carry a time from before the lines
//! above it, or none. The walk therefore stops only at `OLD_LINES` lines in a row that are each dated more than
//! `LATE_APPEND` before the change. A line without a time neither counts toward the run nor breaks it.

use std::borrow::Cow;
use std::fs::File;
use std::os::unix::fs::FileExt;

use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use memchr::memrchr;
use serde::Deserialize;

/// The longest delay expected between the time a line carries and its append, for lines appended in bulk.
const LATE_APPEND: SignedDuration = SignedDuration::from_hours(1);
/// The old lines in a row that end the walk. It passes over a shorter burst of lines that are later than that.
pub(crate) const OLD_LINES: usize = 16;
/// The bytes of one read. A longer line doubles the read until its start is found.
const CHUNK: usize = 1 << 20;

#[derive(Deserialize)]
struct Stamp<'a> {
  #[serde(borrow)]
  timestamp: Option<Cow<'a, str>>,
}

fn line_time(line: &[u8]) -> Option<Timestamp> {
  serde_json::from_slice::<Stamp>(line).ok()?.timestamp?.parse().ok()
}

/// What one walk covered.
pub(crate) struct Walk {
  /// The offset of the first line the walk took.
  pub(crate) start: u64,
  /// The offset after the last complete line the walk took.
  pub(crate) end: u64,
  /// The walk holds every answer sent since any time at or after this one.
  pub(crate) since: Timestamp,
  /// The bytes read from the file.
  pub(crate) read: u64,
}

/// Gives `take` each complete line before offset `end` of `file`, last line first, back to the start of the part that
/// can hold an answer sent at or after `changed`. A line still being written at `end` is left out.
///
/// A walk that wants to read past offset `pause` asks `floor_of` how far back it may go: the offset
/// of a line start at or before `pause`, or 0 for the whole file. A walk that takes every line down
/// to that floor answers `since` as [`Timestamp::MIN`] and `start` as the floor.
pub(crate) fn walk_back(
  file: &File,
  end: u64,
  changed: Timestamp,
  pause: u64,
  floor_of: impl FnOnce() -> Result<u64>,
  mut take: impl FnMut(&[u8]),
) -> Result<Walk> {
  let old = changed.checked_sub(LATE_APPEND).unwrap_or(Timestamp::MIN);
  let mut walk = Walk { start: end, end, since: changed, read: 0 };
  let mut buffer = Vec::new();
  // The file offset of `buffer[0]`; the buffer ends where the last line taken starts.
  let mut base = end;
  let mut old_lines = 0;
  let mut floor = pause;
  let mut floor_of = Some(floor_of);
  while old_lines < OLD_LINES {
    let newline = buffer.len().checked_sub(1).and_then(|last| memrchr(b'\n', &buffer[..last]));
    let at = match newline {
      Some(newline) => newline + 1,
      None if base > floor => {
        // A read that a floor cut short is filled up by the next one, so a walk without a
        // checkpoint reads whole chunks.
        let whole = CHUNK.max(buffer.len()) - walk.read as usize % CHUNK;
        let more = whole.min(usize::try_from(base - floor).unwrap_or(usize::MAX));
        base -= more as u64;
        let mut grown = vec![0; more + buffer.len()];
        file.read_exact_at(&mut grown[..more], base)?;
        grown[more..].copy_from_slice(&buffer);
        buffer = grown;
        walk.read += more as u64;
        continue;
      }
      None if base > 0 && floor_of.is_some() => {
        floor = floor_of.take().map_or(Ok(0), |floor_of| floor_of())?;
        continue;
      }
      None if buffer.is_empty() => {
        // The walk took every line back to the floor.
        walk.since = Timestamp::MIN;
        break;
      }
      None => 0,
    };
    let line = &buffer[at..];
    walk.start = base + at as u64;
    if line.ends_with(b"\n") {
      take(line);
      match line_time(line) {
        Some(time) if time < old => old_lines += 1,
        Some(_) => old_lines = 0,
        None => {}
      }
    } else {
      walk.end = walk.start;
    }
    buffer.truncate(at);
  }
  Ok(walk)
}
