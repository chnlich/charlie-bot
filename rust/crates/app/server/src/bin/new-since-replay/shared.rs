//! The machinery the replay's parent and worker modules share: timestamp parsing, the event-file probe/scan/cut
//! pipeline, output projection and the older-page seek's page-size cap. A leaf module — it imports nothing from
//! the bin's other modules, so the parent and `worker` can both use it without a module cycle.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use charliebot_core::event_types;
use charliebot_store::RECEIVED_INDEX;

/// The largest page the events route serves (`session-api` detail.rs
/// `EVENTS_PAGE_MAX_LIMIT`), which the page's seek clamp matches. Each seek
/// request asks for the gap it still must cover — the events between the
/// paging cursor and the stored position — capped here, so a deep open lands
/// in a request or two instead of a hundred 40-event pages.
pub(crate) const SEEK_PAGE_MAX: usize = 16_384;

/// The message fields the For-you filter and the new-since spec read, plus the platform blocks' nudge-key
/// presence (`summonPlatformOf` checks `Object.hasOwn(block, 'nudge_of')` and nothing else of a block). Tool
/// payloads, thinking and long bodies cannot change either answer, so `content` keeps its head only.
const MESSAGE_FIELDS: &[&str] =
  &["role", event_types::EVENT_INDEX, RECEIVED_INDEX, "platform", "refused_send"];
const PLATFORM_FIELDS: &[&str] = &["slack", "discord", "feishu"];
/// `content` is cut here: the row tests read its first few dozen bytes (the error and legacy-line prefixes), and
/// 512 leaves every prefix test whole while keeping assistant bodies out of the record.
const CONTENT_KEEP_CHARS: usize = 512;
/// The first and last line probes read at most this many bytes: a longer edge line answers no timestamp and the
/// file takes the spanning path, which scans it properly.
const EDGE_PROBE_BYTES: u64 = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Timestamps
// ---------------------------------------------------------------------------

/// A timestamp as a single comparable integer: microseconds since the epoch, UTC. Both the recording's open
/// stamps ("YYYY-MM-DD HH:MM:SS.mmm") and the event log's ISO stamps parse to it. A stamp in another zone or
/// shape answers `None`, and the caller carries the previous line's stamp forward.
pub(crate) fn ts_key(raw: &str) -> Option<u64> {
  let b = raw.as_bytes();
  if b.len() < 19 {
    return None;
  }
  let digits = |from: usize, len: usize| -> Option<u64> {
    let slice = raw.get(from..from + len)?;
    slice.bytes().all(|c| c.is_ascii_digit()).then(|| slice.parse().ok()).flatten()
  };
  if b.get(4) != Some(&b'-')
    || b.get(7) != Some(&b'-')
    || !(b.get(10) == Some(&b'T') || b.get(10) == Some(&b' '))
    || b.get(13) != Some(&b':')
    || b.get(16) != Some(&b':')
  {
    return None;
  }
  let (year, month, day) = (digits(0, 4)?, digits(5, 2)?, digits(8, 2)?);
  let (hour, minute, second) = (digits(11, 2)?, digits(14, 2)?, digits(17, 2)?);
  let mut micros = 0u64;
  let mut index = 19;
  if b.get(index) == Some(&b'.') {
    index += 1;
    let start = index;
    while index < b.len() && b[index].is_ascii_digit() {
      index += 1;
    }
    let fraction = raw.get(start..index)?;
    if fraction.is_empty() {
      return None;
    }
    let mut padded = fraction.to_string();
    while padded.len() < 6 {
      padded.push('0');
    }
    padded.truncate(6);
    micros = padded.parse().ok()?;
  }
  match raw.get(index..) {
    Some("Z") | Some("+00:00") | Some("-00:00") | Some("") | None => {}
    _ => return None,
  }
  let days = days_from_civil(year as i32, month as u32, day as u32);
  let seconds = ((days * 24 + hour as i64) * 60 + minute as i64) * 60 + second as i64;
  Some((seconds as u64) * 1_000_000 + micros)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
  let year = if month <= 2 { year - 1 } else { year } as i64;
  let era = if year >= 0 { year } else { year - 399 } / 400;
  let yoe = year - era * 400;
  let mp = (month as i64 + 9) % 12;
  let doy = (153 * mp + 2) / 5 + day as i64 - 1;
  let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
  era * 146097 + doe - 719468
}

/// The timestamp a log line carries, or `None` when the line has none the reader can place.
fn line_timestamp(line: &[u8]) -> Option<u64> {
  let text = std::str::from_utf8(line).ok()?;
  let trimmed = text.trim();
  if trimmed.is_empty() {
    return None;
  }
  let value: Value = serde_json::from_str(trimmed).ok()?;
  ts_key(value.get("timestamp")?.as_str()?)
}

// ---------------------------------------------------------------------------
// Event files
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum FilePlan {
  /// Every line precedes the first open: link the real file.
  Whole,
  /// The file's lines straddle the opens: a managed file that grows to each open's cutoff.
  Span,
  /// The file starts after the last open: absent from the scratch session.
  Absent,
}

/// One event log the replay truncates: an archive file or the live `chat_events.jsonl`.
pub(crate) struct EventFile {
  /// The real path the scratch file links to or copies lines from.
  pub(crate) source: PathBuf,
  /// Physical line count.
  pub(crate) line_count: usize,
  /// The first and last lines' own timestamps; `None` answers take the spanning path.
  pub(crate) first_ts: Option<u64>,
  pub(crate) last_ts: Option<u64>,
  /// Whether this is the live log (the last file in the session's index order).
  pub(crate) live: bool,
  /// The spanning file's per-line scan; filled only for `FilePlan::Span`.
  pub(crate) scan: Option<FileScan>,
}

/// The cheap probe every file pays: line count by newline bytes, and the two edge lines' timestamps.
struct Probe {
  line_count: usize,
  first_ts: Option<u64>,
  last_ts: Option<u64>,
}

impl EventFile {
  pub(crate) fn probe(path: &Path, live: bool) -> Result<Self, String> {
    let probe = probe_file(path)?;
    Ok(Self {
      source: path.to_path_buf(),
      line_count: probe.line_count,
      first_ts: probe.first_ts,
      last_ts: probe.last_ts,
      live,
      scan: None,
    })
  }
}

/// Count the file's physical lines and read the first and last lines' timestamps, without parsing the
/// middle: the head and tail probes cap at [`EDGE_PROBE_BYTES`], and an edge line past the cap answers
/// `None`, which routes the file to the spanning scan.
fn probe_file(path: &Path) -> Result<Probe, String> {
  let mut file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
  let len = file.metadata().map_err(|error| error.to_string())?.len();
  if len == 0 {
    return Ok(Probe { line_count: 0, first_ts: None, last_ts: None });
  }
  // The first line: up to the probe cap, complete when a newline lands inside it.
  let mut head = Vec::new();
  (&mut file).take(EDGE_PROBE_BYTES).read_to_end(&mut head).map_err(|error| error.to_string())?;
  let first_line = head.split(|byte| *byte == b'\n').next().unwrap_or(&[]);
  let first_ts = line_timestamp(first_line);
  // The last line: the tail's last non-empty segment, complete when the tail holds its start.
  let tail_len = len.min(EDGE_PROBE_BYTES);
  file.seek(SeekFrom::End(-(tail_len as i64))).map_err(|error| error.to_string())?;
  let mut tail = Vec::new();
  file.read_to_end(&mut tail).map_err(|error| error.to_string())?;
  let last_line =
    tail.rsplit(|byte| *byte == b'\n').find(|segment| !segment.is_empty()).unwrap_or(&[]);
  let last_ts = line_timestamp(last_line);
  // The physical line count: newline bytes plus a trailing partial line.
  file.seek(SeekFrom::Start(0)).map_err(|error| error.to_string())?;
  let mut newlines = 0usize;
  let mut last_byte = b'\n';
  let mut chunk = vec![0u8; 1 << 20];
  loop {
    let read = file.read(&mut chunk).map_err(|error| error.to_string())?;
    if read == 0 {
      break;
    }
    newlines += chunk[..read].iter().filter(|byte| **byte == b'\n').count();
    last_byte = chunk[read - 1];
  }
  let line_count = newlines + usize::from(last_byte != b'\n');
  Ok(Probe { line_count, first_ts, last_ts })
}

/// The per-line timestamps and byte offsets of a spanning file, scanned once. The scan stops at the first
/// line stamped past the session's last open: every later line is past every open, so the cutoffs never
/// reach it. A line without its own stamp inherits the previous line's — the same carry the page's order
/// implies.
pub(crate) struct FileScan {
  /// One entry per scanned line, in file order.
  timestamps: Vec<u64>,
  /// The byte offset each scanned line starts at.
  starts: Vec<u64>,
  /// The byte offset just past the last scanned line: the end a full cut copies to.
  end: u64,
}

impl FileScan {
  pub(crate) fn read(path: &Path, stop_ts: u64) -> Result<Self, String> {
    let file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut timestamps = Vec::new();
    let mut starts = Vec::new();
    let mut carry = 0u64;
    let mut pos = 0u64;
    let mut end = 0u64;
    let mut line = Vec::new();
    loop {
      line.clear();
      let read = reader.read_until(b'\n', &mut line).map_err(|error| error.to_string())?;
      if read == 0 {
        break;
      }
      let start = pos;
      pos += read as u64;
      if let Some(ts) = line_timestamp(&line) {
        carry = ts;
      }
      if carry > stop_ts {
        break;
      }
      timestamps.push(carry);
      starts.push(start);
      end = pos;
    }
    Ok(Self { timestamps, starts, end })
  }

  /// The count of leading lines whose stamps are not past `open_ts`: the first line stamped later ends the
  /// page's history at this open.
  pub(crate) fn cutoff_at(&self, open_ts: u64) -> usize {
    self.timestamps.iter().position(|ts| *ts > open_ts).unwrap_or(self.timestamps.len())
  }

  /// The byte offset just past line `cutoff`'s predecessor — the copy or truncate point for that cut.
  fn byte_end(&self, cutoff: usize) -> u64 {
    if cutoff >= self.starts.len() { self.end } else { self.starts[cutoff] }
  }
}

/// Grow or shrink a spanning file's managed copy to `cutoff` lines. Opens ascend, so the common case appends
/// the lines the previous open did not have; a shrink only answers a timestamp that moved backward.
pub(crate) fn materialize_span(
  file: &EventFile,
  scan: &FileScan,
  target: &Path,
  cutoff: usize,
  written: &mut usize,
) -> Result<(), String> {
  if cutoff == *written {
    return Ok(());
  }
  if cutoff > *written {
    let start = scan.byte_end(*written);
    let end = scan.byte_end(cutoff);
    let mut source =
      File::open(&file.source).map_err(|error| format!("{}: {error}", file.source.display()))?;
    source.seek(SeekFrom::Start(start)).map_err(|error| error.to_string())?;
    let mut sink = OpenOptions::new()
      .create(true)
      .append(true)
      .open(target)
      .map_err(|error| format!("{}: {error}", target.display()))?;
    std::io::copy(&mut source.take(end - start), &mut sink).map_err(|error| error.to_string())?;
  } else {
    let sink = OpenOptions::new()
      .write(true)
      .open(target)
      .map_err(|error| format!("{}: {error}", target.display()))?;
    sink.set_len(scan.byte_end(cutoff)).map_err(|error| error.to_string())?;
  }
  *written = cutoff;
  Ok(())
}

// ---------------------------------------------------------------------------
// The scratch home's links
// ---------------------------------------------------------------------------

pub(crate) fn link_into(source: &Path, target: &Path) {
  if target.symlink_metadata().is_ok() {
    return;
  }
  #[cfg(unix)]
  std::os::unix::fs::symlink(source, target)
    .unwrap_or_else(|error| panic!("{} -> {}: {error}", source.display(), target.display()));
  #[cfg(not(unix))]
  std::fs::copy(source, target)
    .unwrap_or_else(|error| panic!("{} -> {}: {error}", source.display(), target.display()));
}

// ---------------------------------------------------------------------------
// The older-page seek's row test and output projection
// ---------------------------------------------------------------------------

/// Whether a projected message is one the unread dot counts — the page's `Chat.NewSince.isNewRow`: a web
/// reply, a reply notice, or an error row (a system message behind the error prefix).
pub(crate) fn message_is_new_row(message: &Value, last_seen: u64) -> bool {
  let Some(index) = message[event_types::EVENT_INDEX].as_u64() else { return false };
  if index <= last_seen {
    return false;
  }
  match message["role"].as_str() {
    Some(event_types::WEB_REPLY) | Some(event_types::WEB_REPLY_NOTICE) => true,
    Some("system") => {
      message["content"].as_str().is_some_and(|content| content.starts_with("Error: "))
    }
    _ => false,
  }
}

/// One message reduced to the fields the For-you filter and the spec read. A platform block keeps only the
/// `nudge_of` key's presence, which is all `summonPlatformOf` tests.
fn project_message(message: &Value) -> Value {
  let mut out = Map::new();
  for field in MESSAGE_FIELDS {
    if let Some(value) = message.get(*field) {
      out.insert((*field).to_string(), value.clone());
    }
  }
  for platform in PLATFORM_FIELDS {
    match message.get(*platform) {
      Some(Value::Object(block)) => {
        let mut kept = Map::new();
        if block.contains_key(event_types::NUDGE_OF) {
          kept.insert(event_types::NUDGE_OF.to_string(), Value::Null);
        }
        out.insert((*platform).to_string(), Value::Object(kept));
      }
      Some(other) => {
        out.insert((*platform).to_string(), other.clone());
      }
      None => {}
    }
  }
  if let Some(content) = message.get("content") {
    let kept = match content {
      Value::String(text) => {
        let mut clipped = text.chars().take(CONTENT_KEEP_CHARS).collect::<String>();
        if text.chars().count() > CONTENT_KEEP_CHARS {
          clipped.push_str("...");
        }
        Value::String(clipped)
      }
      other => other.clone(),
    };
    out.insert("content".to_string(), kept);
  }
  Value::Object(out)
}

pub(crate) fn project_messages(messages: Option<&Vec<Value>>) -> Vec<Value> {
  messages.map(|list| list.iter().map(project_message).collect()).unwrap_or_default()
}
