//! A session's lifecycle state and the time of its last chat event, read from its chat log.
//!
//! [`latest_lifecycle`] and [`latest_closed_at`] read every archived and live line, which is right for a selection
//! that judges a few sessions. [`latest_closed_at_fast`] answers the same question for a sweep of every session: a
//! fact checkpoint that still covers the history answers it from its header and facts line plus the log's tail, and
//! a session without a usable checkpoint falls back to the full read.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use charliebot_core::event_types;
use charliebot_core::text_repr::sha256_bytes_hex;
use serde_json::Value;

use crate::chat_events::{self, LineRule, LogReadError};
use crate::event_types::FileIdentity;
use crate::layout;
use crate::log_prefix::WINDOW_BYTES;
use crate::metadata::{ARCHIVE_OFFSET, UtcDateTime};

/// The lifecycle event types that decide whether a session's task is closed: a clone start, a close or a reopen.
const LIFECYCLE_TYPES: [&str; 3] =
  [event_types::CLONE_START, event_types::TASK_CLOSED, event_types::TASK_REOPENED];

/// The close time of the session at `session_dir` when the session closed at a `task_closed` event: its latest lifecycle
/// event is that close. `None` for every other session, so a task that was never closed is never aged from its close.
pub fn latest_closed_at(session_dir: &Path) -> Result<Option<UtcDateTime>> {
  match latest_lifecycle(session_dir)? {
    Some(event) if event_kind(&event) == Some(event_types::TASK_CLOSED) => {
      closed_timestamp(&event).map(Some)
    }
    _ => Ok(None),
  }
}

/// [`latest_closed_at`] answered through the session's fact checkpoint when the checkpoint still covers its history.
/// A session whose checkpoint is absent, of another version or fails its coverage check gets the full log read.
pub fn latest_closed_at_fast(session_dir: &Path) -> Result<Option<UtcDateTime>> {
  match checkpoint_close_time(session_dir)? {
    Some(answer) => Ok(answer),
    None => latest_closed_at(session_dir),
  }
}

/// The timestamp of the last event of the session's chat log: the last non-blank line of the live log, or of the
/// newest archive when the live log holds none. `None` when the log holds no line whose timestamp parses, so a caller
/// that needs proof of idleness treats the session as not idle.
pub fn last_event_timestamp(session_dir: &Path) -> Result<Option<UtcDateTime>> {
  let paths = chat_events::session_log_paths(session_dir).with_context(|| {
    format!("reading directory {}", layout::archives_dir(session_dir).display())
  })?;
  for path in paths.iter().rev() {
    for line in last_lines(path, 16)? {
      let Ok(text) = std::str::from_utf8(&line) else { continue };
      let Ok(event) = chat_events::decode_line(text.as_bytes()) else { continue };
      let Some(timestamp) = event.get("timestamp").and_then(Value::as_str) else { continue };
      return parse_timestamp(timestamp).map(Some);
    }
  }
  Ok(None)
}

/// The latest lifecycle event of the session at `session_dir`, read through its archives and live log. A line that is
/// not JSON is reported as `session_lifecycle_chat_event_skipped` and skipped, so one torn line does not stop the
/// scan of the lines after it. A line that decodes to something other than an object still fails the scan.
pub fn latest_lifecycle(session_dir: &Path) -> Result<Option<Value>> {
  let event_paths = chat_events::session_log_paths(session_dir).with_context(|| {
    format!("reading directory {}", layout::archives_dir(session_dir).display())
  })?;
  let mut latest = None;
  for event_path in event_paths {
    let lines = chat_events::read_chat_lines(&event_path, LineRule::PerLine)
      .with_context(|| format!("reading chat events {}", event_path.display()))?;
    for line in lines {
      let line = match line {
        Ok(line) => line,
        Err(LogReadError::Line { number, error, .. }) => {
          return Err(error).with_context(|| format!("reading {}:{number}", event_path.display()));
        }
        Err(error) => return Err(error.into()),
      };
      let event: Value = match line.decode() {
        Ok(event) => event,
        Err(error) => {
          tracing::warn!(
            path = %event_path.display(),
            line = line.number,
            error = %error,
            "session_lifecycle_chat_event_skipped"
          );
          continue;
        }
      };
      event.as_object().with_context(|| {
        format!("chat event at {}:{} is not an object", event_path.display(), line.number)
      })?;
      if is_lifecycle(&event) {
        latest = Some(event);
      }
    }
  }
  Ok(latest)
}

/// The `type` of a chat event, or `None` when it has none.
pub fn event_kind(event: &Value) -> Option<&str> {
  event.get("type").and_then(Value::as_str)
}

/// The time a `task_closed` event records.
pub fn closed_timestamp(event: &Value) -> Result<UtcDateTime> {
  let timestamp = event
    .get("timestamp")
    .and_then(Value::as_str)
    .with_context(|| "task_closed event has no timestamp")?;
  parse_timestamp(timestamp)
}

/// An RFC 3339 timestamp as UTC.
pub fn parse_timestamp(timestamp: &str) -> Result<UtcDateTime> {
  UtcDateTime::parse(timestamp).with_context(|| format!("invalid session timestamp: {timestamp}"))
}

/// Whether the event is one of the lifecycle types that decide a session's task state.
fn is_lifecycle(event: &Value) -> bool {
  event_kind(event).is_some_and(|kind| LIFECYCLE_TYPES.contains(&kind))
}

/// The close time a verified checkpoint answers: `Some(None)` for a session whose covered history ends open, or
/// `None` when no checkpoint of the current version covers the history and the caller reads the log in full.
fn checkpoint_close_time(session_dir: &Path) -> Result<Option<Option<UtcDateTime>>> {
  let checkpoint_path = layout::fact_checkpoint_path(session_dir);
  let file = match File::open(&checkpoint_path) {
    Ok(file) => file,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(crate::path_error(&checkpoint_path, error).into()),
  };
  let mut lines = BufReader::new(file);
  let mut header = String::new();
  let mut facts = String::new();
  // A checkpoint torn between its header and facts lines answers nothing; the full read decides.
  if lines.read_line(&mut header).is_err() || lines.read_line(&mut facts).is_err() {
    return Ok(None);
  }
  let Some(checkpoint) = CheckpointHeader::parse(&header) else { return Ok(None) };
  let Ok(facts_value) = serde_json::from_str::<Value>(facts.trim_end()) else { return Ok(None) };
  let Some(task_facts) = facts_value.get("facts") else { return Ok(None) };
  let Some(task_state) = task_facts.get("task_state").and_then(Value::as_str) else {
    return Ok(None);
  };
  let close_timestamp = task_facts
    .get("close_events")
    .and_then(Value::as_array)
    .and_then(|events| events.last())
    .and_then(|event| event.get("timestamp"))
    .and_then(Value::as_str)
    .map(str::to_string);

  // The checkpoint covers the history only while the live log still holds its offset bytes with the same window
  // digest, the archives hold the same files and the metadata still counts the same archived events.
  let live_path = layout::chat_events_path(session_dir);
  let live_size = FileIdentity::read(&live_path)?.map(|identity| identity.size()).unwrap_or(0);
  if checkpoint.offset > live_size
    || !covers_window(&live_path, checkpoint.offset, &checkpoint.tail_sha)?
    || !covers_archives(session_dir, &checkpoint.archives)?
    || !covers_archive_offset(session_dir, checkpoint.archived)?
  {
    return Ok(None);
  }

  // Events past the checkpoint's offset are the log's tail alone: archives are immutable and a rotation rewrites
  // the live log, which the window check above already refuses.
  let tail = read_range(&live_path, checkpoint.offset, live_size)?;
  if let Some(event) = latest_lifecycle_bytes(&tail)? {
    return if event_kind(&event) == Some(event_types::TASK_CLOSED) {
      Ok(Some(Some(closed_timestamp(&event)?)))
    } else {
      Ok(Some(None))
    };
  }
  if task_state == "open" {
    return Ok(Some(None));
  }
  // A closed task state with no recorded close cannot name its close time; the full read decides.
  let Some(timestamp) = close_timestamp else { return Ok(None) };
  Ok(Some(Some(parse_timestamp(&timestamp)?)))
}

/// The fields of a checkpoint's header line that the coverage check compares.
struct CheckpointHeader {
  offset: u64,
  tail_sha: String,
  archives: Value,
  archived: u64,
}

impl CheckpointHeader {
  fn parse(header: &str) -> Option<Self> {
    let value: Value = serde_json::from_str(header).ok()?;
    if value.get("version")?.as_u64()? != layout::FACT_CHECKPOINT_VERSION {
      return None;
    }
    Some(Self {
      offset: value.get("offset")?.as_u64()?,
      tail_sha: value.get("tail_sha")?.as_str()?.to_string(),
      archives: value.get("archives")?.clone(),
      archived: value.get("archived")?.as_u64()?,
    })
  }
}

/// Whether the live log's bytes `[offset - WINDOW_BYTES, offset)` still digest to `tail_sha` and a line ends at
/// `offset`. An offset of 0 covers an empty prefix and always holds.
fn covers_window(live_path: &Path, offset: u64, tail_sha: &str) -> Result<bool> {
  if offset == 0 {
    return Ok(true);
  }
  let window_start = offset.saturating_sub(WINDOW_BYTES as u64);
  let window = read_range(live_path, window_start, offset)?;
  if window.last() != Some(&b'\n') {
    return Ok(false);
  }
  Ok(sha256_bytes_hex(&window) == tail_sha)
}

/// Whether the session's archive files are the ones the checkpoint's header names, in order: each mark's name, size
/// and nanosecond mtime.
fn covers_archives(session_dir: &Path, archives: &Value) -> Result<bool> {
  let Some(expected) = archives.as_array() else { return Ok(false) };
  let dir = layout::archives_dir(session_dir);
  let entries = match std::fs::read_dir(&dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(expected.is_empty()),
    Err(error) => return Err(crate::path_error(&dir, error).into()),
  };
  let mut paths: Vec<PathBuf> = Vec::new();
  for entry in entries {
    let entry = entry.map_err(|error| crate::path_error(&dir, error))?;
    if chat_events::is_chat_events_archive(&entry.file_name().to_string_lossy()) {
      paths.push(entry.path());
    }
  }
  paths.sort_by_key(|path| path.file_name().map(|name| name.to_os_string()));
  if paths.len() != expected.len() {
    return Ok(false);
  }
  for (path, mark) in paths.iter().zip(expected) {
    let Some(identity) = FileIdentity::read(path)? else { return Ok(false) };
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let size = mark.get("size").and_then(Value::as_u64);
    let mtime_ns = mark.get("mtime_ns").and_then(Value::as_i64).map(i128::from);
    if mark.get("name").and_then(Value::as_str) != Some(name)
      || size != Some(identity.size())
      || mtime_ns != Some(identity.mtime_ns)
    {
      return Ok(false);
    }
  }
  Ok(true)
}

/// Whether the session metadata still counts the archived events the checkpoint folded.
fn covers_archive_offset(session_dir: &Path, archived: u64) -> Result<bool> {
  let metadata_path = layout::metadata_path(session_dir);
  let text = match std::fs::read_to_string(&metadata_path) {
    Ok(text) => text,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(archived == 0),
    Err(error) => return Err(crate::path_error(&metadata_path, error).into()),
  };
  let Ok(value) = serde_json::from_str::<Value>(&text) else { return Ok(false) };
  let actual = value.get(ARCHIVE_OFFSET).and_then(Value::as_i64).map(|offset| offset.max(0) as u64);
  Ok(actual.unwrap_or(0) == archived)
}

/// The bytes of `path` in `[start, end)`, empty when the range is empty.
fn read_range(path: &Path, start: u64, end: u64) -> Result<Vec<u8>> {
  if end <= start {
    return Ok(Vec::new());
  }
  let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
  file.seek(SeekFrom::Start(start)).with_context(|| format!("seeking {}", path.display()))?;
  let mut bytes = vec![0u8; (end - start) as usize];
  file.read_exact(&mut bytes).with_context(|| format!("reading {}", path.display()))?;
  Ok(bytes)
}

/// The newest lifecycle event in `bytes`, one JSON event per line, with the full read's skip rules: a line that is
/// not UTF-8 fails the scan and a line that does not decode is skipped.
fn latest_lifecycle_bytes(bytes: &[u8]) -> Result<Option<Value>> {
  let mut latest = None;
  for line in bytes.split(|byte| *byte == b'\n') {
    if line.iter().all(|byte| byte.is_ascii_whitespace()) {
      continue;
    }
    let text = std::str::from_utf8(line).context("a chat log tail line is not UTF-8")?;
    let event: Value = match chat_events::decode_line(text.as_bytes()) {
      Ok(event) => event,
      Err(_) => continue,
    };
    if !event.is_object() {
      anyhow::bail!("a chat log tail line is not an object");
    }
    if is_lifecycle(&event) {
      latest = Some(event);
    }
  }
  Ok(latest)
}

/// Up to `count` non-blank lines of `path`, last first. The window grows until a line's start is found or the file's
/// start is reached, so a line longer than the first window is still read whole.
fn last_lines(path: &Path, count: usize) -> Result<Vec<Vec<u8>>> {
  let mut file = match File::open(path) {
    Ok(file) => file,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(crate::path_error(path, error).into()),
  };
  let size = file.metadata().map_err(|error| crate::path_error(path, error))?.len();
  if size == 0 {
    return Ok(Vec::new());
  }
  let mut window = 64 * 1024u64;
  loop {
    let start = size.saturating_sub(window);
    let mut bytes = vec![0u8; (size - start) as usize];
    file.seek(SeekFrom::Start(start)).map_err(|error| crate::path_error(path, error))?;
    file.read_exact(&mut bytes).map_err(|error| crate::path_error(path, error))?;
    let mut parts: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    // The first part is a fragment unless the window reaches the file's start.
    if start > 0 {
      parts.remove(0);
    }
    let mut lines = Vec::new();
    for part in parts.iter().rev() {
      if part.iter().all(|byte| byte.is_ascii_whitespace()) {
        continue;
      }
      lines.push(part.to_vec());
      if lines.len() == count {
        return Ok(lines);
      }
    }
    if start == 0 {
      return Ok(lines);
    }
    window = (window * 4).min(size);
  }
}
