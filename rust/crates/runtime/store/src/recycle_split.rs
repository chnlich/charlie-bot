//! Where a recycle splits the live log, and the scout that finds the split before the event cache lock is taken.
//!
//! The split needs a JSON decode of every line it archives, which takes seconds on a log of hundreds of MB, and a status
//! read of the session waits for the cache lock. So the scout decodes first, under no cache lock. Under the lock, the
//! recycle reads the log again and resumes from the scouted split only when the log still starts with the scouted bytes.
//! Any other log is decoded from its first byte. `Store::use_recycle_scout` turns the scout off.

use std::fs;
use std::path::Path;

use charliebot_core::{str_methods, text_repr};
use serde_json::Value;

use crate::chat_events::decode_line;
use crate::metadata::UtcDateTime;
use crate::{StoreError, StoreResult};

/// The lines of `text`, without their terminators: the `\n`-only split every event reader counts, so a lone `\r` stays
/// inside its line. A `\r` right before the `\n` is part of the terminator.
pub(crate) fn lines(text: &str) -> impl Iterator<Item = &str> {
  text.split_terminator('\n').map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// The byte where the kept part of `text` starts: the first non-blank line at or after `from` that is not an event older
/// than `cutoff`, or the end of `text`. `from` is a line start, and every non-blank line before it is such an event.
pub(crate) fn split_point(
  text: &str,
  from: usize,
  cutoff: UtcDateTime,
  live_path: &Path,
) -> StoreResult<usize> {
  let first_number = memchr::memchr_iter(b'\n', &text.as_bytes()[..from]).count() + 1;
  let mut offset = from;
  for (index, terminated) in text[from..].split_inclusive('\n').enumerate() {
    let line = terminated.strip_suffix('\n').unwrap_or(terminated);
    let line = str_methods::strip(line);
    if !line.is_empty() && !archives_line(line, cutoff, live_path, first_number + index)? {
      break;
    }
    offset += terminated.len();
  }
  Ok(offset)
}

/// The whole lines of the live log that precede its split, read with no cache lock held. Empty when the log cannot be
/// read or split: the locked pass then reads it from the first byte and raises the error.
pub(crate) fn scout(live_path: &Path, cutoff: UtcDateTime) -> Vec<u8> {
  let Ok(mut raw) = fs::read(live_path) else { return Vec::new() };
  // An append in progress can leave a partial last line, which may end inside a UTF-8 character.
  raw.truncate(memchr::memrchr(b'\n', &raw).map_or(0, |newline| newline + 1));
  let split =
    std::str::from_utf8(&raw).ok().and_then(|text| split_point(text, 0, cutoff, live_path).ok());
  raw.truncate(split.unwrap_or(0));
  raw
}

/// Whether a non-blank line before the split point is an event older than `cutoff`. A line that is not JSON, or
/// whose `timestamp` is missing, falsy or unparsable, is not archived and starts the kept part. A JSON value that
/// is not an object, or a truthy `timestamp` that is not a string, fails the archive.
fn archives_line(
  line: &str,
  cutoff: UtcDateTime,
  live_path: &Path,
  line_number: usize,
) -> StoreResult<bool> {
  let Ok(event) = decode_line(str_methods::strip(line).as_bytes()) else {
    tracing::debug!(path = %live_path.display(), line = line_number, "chat_event_archive_parse_skip");
    return Ok(false);
  };
  let Value::Object(event) = event else {
    return Err(StoreError::new(format!(
      "{}:{line_number}: chat event is not a JSON object",
      live_path.display()
    )));
  };
  let timestamp = match event.get("timestamp") {
    Some(timestamp) if text_repr::is_truthy(timestamp) => timestamp,
    _ => return Ok(false),
  };
  let Value::String(timestamp) = timestamp else {
    return Err(StoreError::new(format!(
      "{}:{line_number}: chat event timestamp is not a string",
      live_path.display()
    )));
  };
  let Ok(parsed) = UtcDateTime::parse(timestamp) else {
    tracing::debug!(path = %live_path.display(), line = line_number, "chat_event_archive_ts_parse_skip");
    return Ok(false);
  };
  Ok(parsed < cutoff)
}
