//! The line copy of a session's history into a fork or elone child: the parent's raw event lines, without the events the
//! child must not take.

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;

use charliebot_core::fsutil;

use crate::{StoreError, StoreResult};

/// The bytes that `_REFERENCE_LINE_WS` strips from the edges of a line when it checks for a blank line.
const REFERENCE_LINE_WS: &[u8] = b" \t\r\n\x0b\x0c";

/// `SessionFork._stream_reference_file`: copy the non-blank lines among the first `take` raw lines of `source` into
/// `out`. Returns `(raw, appended)`: the raw lines spent against the budget, blank lines included, and the lines
/// accounted for, one left out by `left_out` included.
/// The whole file must decode as UTF-8, including the lines past the budget. The file maps once and memchr supplies the
/// line boundaries. A non-blank line that is not wrapped in `{}` fails the copy. A CR before the
/// newline is dropped.
pub(crate) fn copy_reference_file(
  out: &mut impl Write,
  source: &Path,
  take: usize,
  left_out: &HashSet<String>,
) -> StoreResult<(usize, usize)> {
  let map = match fsutil::read_or_map_file(source) {
    Ok(map) => map,
    Err(error) => return Err(crate::path_error(source, error)),
  };
  let Some(map) = map else { return Ok((0, 0)) };
  let bytes: &[u8] = &map;
  std::str::from_utf8(bytes)
    .map_err(|error| StoreError::invalid(format!("{}: {error}", source.display())))?;
  let mut raw = 0;
  let mut appended = 0;
  let mut start = 0;
  for boundary in memchr::memchr_iter(b'\n', bytes) {
    if raw >= take {
      break;
    }
    let line = &bytes[start..boundary];
    start = boundary + 1;
    raw += 1;
    appended += usize::from(copy_reference_line(out, line, left_out)?);
  }
  // An unterminated final frame is a frame like any other.
  if raw < take && start < bytes.len() {
    raw += 1;
    appended += usize::from(copy_reference_line(out, &bytes[start..], left_out)?);
  }
  Ok((raw, appended))
}

/// A copy of one raw frame whose content is a non-blank `{}` object, with a CR folded before the write.
fn copy_reference_line(
  out: &mut impl Write,
  line: &[u8],
  left_out: &HashSet<String>,
) -> StoreResult<bool> {
  let content = line.strip_suffix(b"\r").unwrap_or(line);
  let Some(first) = content.iter().position(|byte| !REFERENCE_LINE_WS.contains(byte)) else {
    return Ok(false);
  };
  let last = content
    .iter()
    .rposition(|byte| !REFERENCE_LINE_WS.contains(byte))
    .expect("a line with a non-blank byte has a last one");
  if content[first] != b'{' || content[last] != b'}' {
    let snippet: String = String::from_utf8_lossy(content).trim().chars().take(80).collect();
    return Err(StoreError::invalid(format!(
      "parent event line is not a serialized event object: {snippet:?}"
    )));
  }
  if is_left_out(content, left_out)? {
    return Ok(true);
  }
  out.write_all(content)?;
  out.write_all(b"\n")?;
  Ok(true)
}

/// Whether the event on `line` has an id in `left_out`. Only a line that holds one of the ids is parsed.
fn is_left_out(line: &[u8], left_out: &HashSet<String>) -> StoreResult<bool> {
  if !left_out.iter().any(|id| memchr::memmem::find(line, id.as_bytes()).is_some()) {
    return Ok(false);
  }
  let event: serde_json::Value = serde_json::from_slice(line)?;
  Ok(event.get("id").and_then(serde_json::Value::as_str).is_some_and(|id| left_out.contains(id)))
}
