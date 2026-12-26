//! Reads one history file's lines and keeps the matches. Both [`crate::history_lookup`] and [`crate::scan_memo`] scan
//! through it, so it depends on neither of them.

use std::io::ErrorKind;
use std::path::Path;

use charliebot_core::fsutil::{self, FileBytes};
use memchr::memmem::{self, Finder};

use crate::StoreResult;
use crate::compact::ParseKeys;
use crate::event_types::ChatEvent;
use crate::ndjson;
use crate::parallel_scan;

// The head a type walk reads before it parses a line: a type string within it is proven without the rest of the line.
pub(crate) const TYPE_HEAD_PROOF_BYTES: usize = 256;

/// One scan's physical event count and matching events, each named by its zero-based line position, with the bytes of
/// the matching lines.
#[derive(Clone, Default)]
pub(crate) struct FileMatches {
  pub(crate) event_lines: usize,
  pub(crate) matches: Vec<(usize, ChatEvent)>,
  pub(crate) matched_bytes: usize,
}

impl FileMatches {
  /// Appends the scan of the bytes that follow this one's.
  pub(crate) fn extend(&mut self, next: FileMatches) {
    let lines = self.event_lines;
    self.matches.extend(next.matches.into_iter().map(|(line, event)| (lines + line, event)));
    self.event_lines += next.event_lines;
    self.matched_bytes += next.matched_bytes;
  }
}

pub(crate) fn open_fact_file(path: &Path) -> StoreResult<Option<FileBytes>> {
  match fsutil::read_or_map_file(path) {
    Ok(map) => Ok(map),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(crate::path_error(path, error)),
  }
}

pub(crate) fn scan_bytes(
  bytes: &[u8],
  floor: u64,
  end: u64,
  event_limit: Option<usize>,
  types: Option<&[&str]>,
  id_hints: Option<&[&str]>,
  matches: impl Fn(&ChatEvent) -> bool + Sync,
) -> StoreResult<FileMatches> {
  let floor =
    usize::try_from(floor.min(bytes.len() as u64)).expect("a mapped file offset fits in usize");
  let end =
    usize::try_from(end.min(bytes.len() as u64)).expect("a mapped file offset fits in usize");
  let parts = parallel_scan::scan_parts(bytes, floor, end, |start, stop| {
    scan_range(&bytes[start..stop], event_limit, types, id_hints, &matches)
  });
  let mut scan = FileMatches::default();
  for part in parts {
    scan.extend(part);
  }
  if let Some(limit) = event_limit {
    scan.matches.retain(|(line, _)| *line < limit);
    scan.event_lines = scan.event_lines.min(limit);
  }
  Ok(scan)
}

/// The matches among the lines of `bytes`, at most the first `event_limit` nonblank ones, with their line positions.
fn scan_range(
  bytes: &[u8],
  event_limit: Option<usize>,
  types: Option<&[&str]>,
  id_hints: Option<&[&str]>,
  matches: impl Fn(&ChatEvent) -> bool,
) -> FileMatches {
  let id_hints = id_hints.map(IdHints::new);
  let mut event_lines = 0;
  let mut found = Vec::new();
  let mut matched_bytes = 0;
  // Each thread keeps its own keys, so parsing takes the process-wide key table only once per key name.
  let keys = ParseKeys::default();
  let (mut start, end) = (0, bytes.len());
  while start < end && event_limit.is_none_or(|limit| event_lines < limit) {
    let line_end = memchr::memchr(b'\n', &bytes[start..end]).map_or(end, |offset| start + offset);
    let line = &bytes[start..line_end];
    start = line_end.saturating_add(1);
    if line.iter().all(u8::is_ascii_whitespace) {
      continue;
    }
    let line_index = event_lines;
    event_lines += 1;
    if types.is_some_and(|types| {
      type_head_verdict(&line[..line.len().min(TYPE_HEAD_PROOF_BYTES)], types) == Some(false)
    }) {
      continue;
    }
    if id_hints.as_ref().is_some_and(|hints| !hints.may_be_in(line)) {
      continue;
    }
    let Some(event) = ndjson::parse_file_line(line, &keys) else { continue };
    if types.is_some_and(|types| {
      !types.contains(&event.get("type").and_then(ChatEvent::as_str).unwrap_or(""))
    }) {
      continue;
    }
    if matches(&event) {
      matched_bytes += line.len();
      found.push((line_index, event));
    }
  }
  FileMatches { event_lines, matches: found, matched_bytes }
}

/// The raw-text test that skips the parse of a line holding none of the wanted ids. A scan reads logs of hundreds of
/// megabytes, so the usual answer comes from one substring search per id. Only a line with an escape that can spell an
/// id byte pays for the byte-by-byte decode.
struct IdHints<'a> {
  ids: Vec<(&'a str, Finder<'a>)>,
}

impl<'a> IdHints<'a> {
  fn new(ids: &[&'a str]) -> Self {
    Self { ids: ids.iter().map(|id| (*id, Finder::new(id.as_bytes()))).collect() }
  }

  fn may_be_in(&self, line: &[u8]) -> bool {
    if self.ids.iter().any(|(_, finder)| finder.find(line).is_some()) {
      return true;
    }
    // `\u0020` to `\u007e` spell printable ASCII, and `\/` spells a slash. No other JSON escape spells an id byte.
    let escaped = memmem::find_iter(line, b"\\u00")
      .any(|at| matches!(line.get(at + 4), Some(b'2'..=b'7')))
      || (self.ids.iter().any(|(id, _)| id.contains('/')) && memmem::find(line, b"\\/").is_some());
    escaped && self.ids.iter().any(|(id, _)| line_contains(line, id.as_bytes()))
  }
}

fn line_contains(line: &[u8], needle: &[u8]) -> bool {
  needle.is_empty()
    || (0..line.len()).any(|start| {
      let mut offset = start;
      for expected in needle {
        let Some((actual, next)) = json_ascii_byte(line, offset) else { return false };
        if actual != *expected {
          return false;
        }
        offset = next;
      }
      true
    })
}

/// Decode one raw or JSON-escaped printable ASCII byte from a line.
fn json_ascii_byte(line: &[u8], offset: usize) -> Option<(u8, usize)> {
  match *line.get(offset)? {
    b'\\' => match *line.get(offset + 1)? {
      b'/' => Some((b'/', offset + 2)),
      b'u' => {
        let digits = line.get(offset + 2..offset + 6)?;
        let value = digits.iter().try_fold(0_u16, |value, digit| {
          let digit = match digit {
            b'0'..=b'9' => u16::from(digit - b'0'),
            b'a'..=b'f' => u16::from(digit - b'a' + 10),
            b'A'..=b'F' => u16::from(digit - b'A' + 10),
            _ => return None,
          };
          Some((value << 4) | digit)
        })?;
        u8::try_from(value).ok().map(|byte| (byte, offset + 6))
      }
      _ => None,
    },
    byte if byte.is_ascii() => Some((byte, offset + 1)),
    _ => None,
  }
}

/// `Some(false)` when the `type` string that the head's first bytes serialize is not one of `types`. `None` when the
/// head cannot prove it (a string that runs past the head, or an escape).
pub(crate) fn type_head_verdict(head: &[u8], types: &[&str]) -> Option<bool> {
  let (event_type, _) = if head.starts_with(b"{\"type\"") {
    string_value_after_key(head, b"{\"type\"".len())?
  } else if head.starts_with(b"{\"id\"") {
    let (_, after_id) = string_value_after_key(head, b"{\"id\"".len())?;
    if head.get(after_id) != Some(&b',') {
      return None;
    }
    let mut type_key = after_id + 1;
    while head.get(type_key).is_some_and(u8::is_ascii_whitespace) {
      type_key += 1;
    }
    if !head[type_key..].starts_with(b"\"type\"") {
      return None;
    }
    string_value_after_key(head, type_key + b"\"type\"".len())?
  } else {
    return None;
  };
  Some(types.iter().any(|candidate| candidate.as_bytes() == event_type))
}

fn string_value_after_key(head: &[u8], mut cursor: usize) -> Option<(&[u8], usize)> {
  while head.get(cursor).is_some_and(|byte| matches!(byte, b' ' | b'\t')) {
    cursor += 1;
  }
  if head.get(cursor) != Some(&b':') {
    return None;
  }
  cursor += 1;
  while head.get(cursor).is_some_and(|byte| matches!(byte, b' ' | b'\t')) {
    cursor += 1;
  }
  if head.get(cursor) != Some(&b'"') {
    return None;
  }
  let start = cursor + 1;
  let tail = head.get(start..)?;
  let end = tail.iter().position(|byte| *byte == b'"')?;
  let value = &tail[..end];
  if value.contains(&b'\\') {
    return None;
  }
  Some((value, start + end + 1))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn raw_id_hint_matches_json_escaped_ascii() {
    assert!(line_contains(br#"{"id":"abc\/def\u0031"}"#, b"abc/def1"));
    assert!(!line_contains(br#"{"id":"abc\/def\u0031"}"#, b"abc/def2"));
  }
}
