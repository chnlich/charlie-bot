//! Reads a run event log newest first and decodes its lines under the skip contract. The module reads only the log's
//! bytes, so the run record and the run conclusion modules can both use it without a cycle between them.

use std::path::Path;
use std::vec::IntoIter;

use anyhow::Context;
use charliebot_core::fsutil::FileBytes;
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::ndjson::trim_horizontal_space;
use serde_json::Value;

use crate::run_logs;

/// Decode one run event line under the skip contract. A blank line and a line that is not JSON give `None`, and a
/// line whose bytes are not UTF-8 is repaired with U+FFFD before the parse. A final partial line decodes like any
/// other line.
pub fn parse_event_line(raw: &[u8]) -> Option<Value> {
  match charliebot_core::ndjson::parse_line(raw)? {
    Ok(value) => Some(value),
    Err(error) => {
      tracing::debug!(target: STORE_LOG_TARGET, error = %error, "run_event_line_not_json");
      None
    }
  }
}

/// Visit matching run events newest first, stopping when `visit` returns a value. See [`NewestFirstEvents`].
pub fn visit_events_from_end<T>(
  path: &Path,
  keep_types: &[&str],
  visit: impl FnMut(Value) -> Option<T>,
) -> anyhow::Result<(Option<T>, EventScanStats)> {
  let mut events = NewestFirstEvents::open(path, keep_types)?;
  let value = events.by_ref().find_map(visit);
  Ok((value, events.stats))
}

/// The events of one run event log, newest first, read through one read-only mapping. Only a provable mismatch in
/// the first 256 bytes skips a line without parsing it. Each line's start is one backward `memrchr` from the
/// previous line's start, so a walk that stops at a line leaves the older bytes unscanned.
pub struct NewestFirstEvents<'k> {
  map: Option<FileBytes>,
  end: usize,
  keep_types: &'k [&'k str],
  pending: IntoIter<Value>,
  stats: EventScanStats,
}

/// How far into a line the type proof reads.
const TYPE_FILTER_HEAD_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EventScanStats {
  pub lines_visited: u64,
  pub events_parsed: u64,
}

impl<'k> NewestFirstEvents<'k> {
  /// Read or map `path` for a walk of the events `keep_types` names. A missing log has no events.
  pub fn open(path: &Path, keep_types: &'k [&'k str]) -> anyhow::Result<Self> {
    let map = run_logs::read_bytes(path)
      .with_context(|| format!("opening event log {}", path.display()))?;
    let end = map.as_ref().map_or(0, |map| map.len());
    Ok(Self {
      map,
      end,
      keep_types,
      pending: Vec::new().into_iter(),
      stats: EventScanStats::default(),
    })
  }

  /// The byte range of the next non-empty line, newest first. Blank segments are skipped without a visit.
  fn next_line(&mut self) -> Option<(usize, usize)> {
    let bytes = self.map.as_deref().unwrap_or_default();
    while self.end > 0 {
      let end = self.end;
      let (start, next_end) = match memchr::memrchr(b'\n', &bytes[..end]) {
        Some(newline) => (newline + 1, newline),
        None => (0, 0),
      };
      self.end = next_end;
      if start < end {
        return Some((start, end));
      }
    }
    None
  }
}

impl Iterator for NewestFirstEvents<'_> {
  type Item = Value;

  fn next(&mut self) -> Option<Value> {
    loop {
      if let Some(event) = self.pending.next() {
        return Some(event);
      }
      let (start, end) = self.next_line()?;
      self.stats.lines_visited += 1;
      let bytes = self.map.as_deref().unwrap_or_default();
      let events = parse_kept_line(&bytes[start..end], self.keep_types);
      self.stats.events_parsed += events.len() as u64;
      self.pending = events.into_iter();
    }
  }
}

/// The line's parsed events, or none when its first bytes prove a type the reader does not keep.
fn parse_kept_line(line: &[u8], keep_types: &[&str]) -> Vec<Value> {
  let head = &line[..line.len().min(TYPE_FILTER_HEAD_BYTES)];
  if type_line_proves_rejection(head, keep_types) {
    return Vec::new();
  }
  parse_event_line(line).into_iter().collect()
}

fn type_line_proves_rejection(head: &[u8], keep_types: &[&str]) -> bool {
  let rest = if let Some(rest) = head.strip_prefix(br#"{"type""#) {
    rest
  } else if let Some(rest) = head.strip_prefix(br#"{"id""#) {
    let Some((_, rest)) = first_header_string(rest) else { return false };
    let rest = trim_horizontal_space(rest);
    let Some(rest) = rest.strip_prefix(b",") else { return false };
    let rest = trim_horizontal_space(rest);
    let Some(rest) = rest.strip_prefix(br#""type""#) else { return false };
    rest
  } else {
    return false;
  };
  let Some((event_type, _)) = first_header_string(rest) else { return false };
  let event_type = String::from_utf8_lossy(event_type);
  !keep_types.contains(&event_type.as_ref())
}

fn first_header_string(mut rest: &[u8]) -> Option<(&[u8], &[u8])> {
  rest = trim_horizontal_space(rest);
  rest = rest.strip_prefix(b":")?;
  rest = trim_horizontal_space(rest);
  let quoted = rest.strip_prefix(b"\"")?;
  let end = quoted.iter().position(|byte| *byte == b'\"')?;
  Some((&quoted[..end], &quoted[end + 1..]))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;

  #[test]
  fn reverse_event_reader_parses_only_matching_summary_events() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let mut raw = String::from("{\"type\":\"result\",\"result\":\"done\"}\n");
    for index in 0..256 {
      raw.push_str(&format!(
        "{{\"type\":\"user\",\"id\":\"tool-{index}\",\"blob\":\"{}\"}}\n",
        "x".repeat(1024)
      ));
    }
    assert!(type_line_proves_rejection(
      br#"{"type":"user","id":"tool"}"#,
      &["result", "assistant"]
    ));
    fs::write(&path, raw).unwrap();

    let (summary, stats) = visit_events_from_end(&path, &["result", "assistant"], |event| {
      event.get("result").and_then(serde_json::Value::as_str).map(str::to_string)
    })
    .unwrap();
    assert_eq!(summary.as_deref(), Some("done"));
    assert_eq!(stats.events_parsed, 1, "filtered lines are not parsed into Value objects");
    assert_eq!(stats.lines_visited, 257);
  }

  #[test]
  fn reverse_event_reader_stops_at_the_newest_matching_event() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let mut raw = String::new();
    for index in 0..200 {
      raw.push_str(&format!(
        "{{\"type\":\"user\",\"id\":\"tool-{index}\",\"blob\":\"{}\"}}\n",
        "x".repeat(1024)
      ));
    }
    raw.push_str("{\"type\":\"result\",\"result\":\"done\"}\n");
    fs::write(&path, &raw).unwrap();

    let (summary, stats) = visit_events_from_end(&path, &["result"], |event| {
      event.get("result").and_then(serde_json::Value::as_str).map(str::to_string)
    })
    .unwrap();
    assert_eq!(summary.as_deref(), Some("done"));
    assert_eq!(stats.lines_visited, 1, "the 200 padding lines before the result are never visited");
    assert_eq!(stats.events_parsed, 1);
  }

  #[test]
  fn reverse_event_reader_visits_each_nonblank_line_newest_first_across_pages() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let mut raw = String::new();
    let mut forward = Vec::new();
    for index in 0..120 {
      let blob = "x".repeat(index * 97 % 9000);
      raw.push_str(&format!("{{\"type\":\"user\",\"id\":\"line-{index}\",\"blob\":\"{blob}\"}}\n"));
      forward.push(format!("line-{index}"));
      if index % 5 == 0 {
        raw.push('\n');
      }
    }
    raw.push_str("{\"type\":\"result\",\"id\":\"last\"}");
    forward.push("last".to_string());
    fs::write(&path, &raw).unwrap();

    let mut newest_first = Vec::new();
    let (_, stats) = visit_events_from_end(&path, &["user", "result"], |event| {
      newest_first.push(event["id"].as_str().unwrap().to_string());
      None::<()>
    })
    .unwrap();
    forward.reverse();
    assert_eq!(newest_first, forward);
    assert_eq!(stats.lines_visited, forward.len() as u64);
  }

  /// The skip contract: a blank line and a line that is not JSON give `None`. A line whose bytes are not UTF-8
  /// is repaired with U+FFFD before the parse.
  #[test]
  fn parse_event_line_applies_the_skip_contract_per_line() {
    let line = |raw: &[u8]| parse_event_line(raw);
    assert_eq!(line(b"{\"i\": 1}"), Some(serde_json::json!({"i": 1})));
    assert_eq!(line(b"  {\"i\": 1}  \n"), Some(serde_json::json!({"i": 1})));
    assert_eq!(line(b""), None);
    assert_eq!(line(b"   "), None);
    assert_eq!(line(b"{not json"), None);
    assert_eq!(line(b"{\"text\": \"ok\xff\"}"), Some(serde_json::json!({"text": "ok\u{fffd}"})));
  }
}
