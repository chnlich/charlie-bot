//! Which of a session's artifact files its own chat log delivered: a web reply or a web status links the file.
//!
//! A log is read from its end, a block at a time, only until every file the caller asks about is found: a delivery
//! follows its page, so the newest pages sit in the last blocks. A file the log never links costs the whole log.
//! Logs are append-only, so each log's memo keeps the range it has read, and a later call reads only what lies
//! outside it.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use charliebot_compat::file_urls::{FILE_SERVER_ROOT_URL, percent_decode_lossy};
use charliebot_core::event_types::{WEB_REPLY, WEB_STATUS};
use charliebot_store::chat_events::{decode_line, session_log_paths};
use memchr::memmem::Finder;
use memchr::{memchr, memrchr};
use serde_json::Value;

/// The bytes of one read. A longer line grows the read to hold it. Tests use a block shorter than one event, so
/// every one of them crosses block boundaries.
const BLOCK: u64 = if cfg!(test) { 64 } else { 1 << 20 };

/// What one log file's complete lines in `low..high` deliver.
#[derive(Default)]
struct LogMemo {
  inode: u64,
  low: u64,
  high: u64,
  delivered: HashSet<String>,
}

/// The delivery memos, one per log file. Each has its own lock, so two requests never read one log twice.
#[derive(Default)]
pub(crate) struct Deliveries {
  logs: Mutex<HashMap<PathBuf, Arc<Mutex<LogMemo>>>>,
}

impl Deliveries {
  /// Which of `wanted`, paths relative to `session_dir/artifacts`, the session's live and archived logs link from a
  /// web reply or a web status. `link_root` is the decoded link text that precedes such a relative path.
  pub(crate) fn of_session(
    &self,
    session_dir: &Path,
    link_root: &str,
    wanted: &HashSet<&str>,
  ) -> io::Result<HashSet<String>> {
    let mut found = HashSet::new();
    // The live log is last in the list and holds the newest events.
    for path in session_log_paths(session_dir)?.into_iter().rev() {
      let memo = {
        let mut logs = self.logs.lock().expect("the delivery memo lock is not poisoned");
        Arc::clone(logs.entry(path.clone()).or_default())
      };
      let mut memo = memo.lock().expect("the log memo lock is not poisoned");
      let missing: Vec<&str> =
        wanted.iter().copied().filter(|file| !found.contains(*file)).collect();
      if missing.is_empty() {
        break;
      }
      read_log(&mut memo, &path, link_root, &missing)?;
      found.extend(
        missing.into_iter().filter(|file| memo.delivered.contains(*file)).map(str::to_owned),
      );
    }
    Ok(found)
  }
}

/// Reads what `path` has gained above the memo's range, then extends the range downwards until it delivers every
/// file of `missing` or reaches the start of the log.
fn read_log(memo: &mut LogMemo, path: &Path, link_root: &str, missing: &[&str]) -> io::Result<()> {
  let file = match File::open(path) {
    Ok(file) => file,
    // Archiving moves a log between the listing and the read.
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(error),
  };
  let meta = file.metadata()?;
  if meta.ino() != memo.inode || meta.len() < memo.high {
    let end = last_line_end(&file, meta.len())?;
    *memo = LogMemo { inode: meta.ino(), low: end, high: end, ..LogMemo::default() };
  }
  let mut block = BLOCK;
  while memo.high < meta.len() {
    let lines = read_range(&file, memo.high, meta.len().min(memo.high + block))?;
    match memrchr(b'\n', &lines) {
      Some(last) => {
        deliveries_in(&lines[..=last], path, link_root, &mut memo.delivered);
        memo.high += last as u64 + 1;
        block = BLOCK;
      }
      // A line still being written has no newline and stays for the next call.
      None if memo.high + block >= meta.len() => break,
      None => block *= 2,
    }
  }
  let mut block = BLOCK;
  while memo.low > 0 && !missing.iter().all(|file| memo.delivered.contains(*file)) {
    let start = memo.low.saturating_sub(block);
    let lines = read_range(&file, start, memo.low)?;
    // A block that starts inside a line leaves that line for the block below.
    let first = if start == 0 { Some(0) } else { memchr(b'\n', &lines).map(|at| at + 1) };
    match first.filter(|&first| first < lines.len()) {
      Some(first) => {
        deliveries_in(&lines[first..], path, link_root, &mut memo.delivered);
        memo.low = start + first as u64;
        block = BLOCK;
      }
      None => block *= 2,
    }
  }
  Ok(())
}

fn read_range(file: &File, start: u64, end: u64) -> io::Result<Vec<u8>> {
  let mut bytes = vec![0; (end - start) as usize];
  file.read_exact_at(&mut bytes, start)?;
  Ok(bytes)
}

/// The offset just past the last newline before `length`, or 0.
fn last_line_end(file: &File, length: u64) -> io::Result<u64> {
  let mut end = length;
  while end > 0 {
    let start = end.saturating_sub(BLOCK);
    if let Some(at) = memrchr(b'\n', &read_range(file, start, end)?) {
      return Ok(start + at as u64 + 1);
    }
    end = start;
  }
  Ok(0)
}

/// Adds the pages that the web replies and web statuses among the complete `lines` link.
fn deliveries_in(lines: &[u8], path: &Path, link_root: &str, found: &mut HashSet<String>) {
  let mount = Finder::new(FILE_SERVER_ROOT_URL.as_bytes());
  let mut rest = lines;
  while let Some(at) = mount.find(rest) {
    let start = memrchr(b'\n', &rest[..at]).map_or(0, |newline| newline + 1);
    let end = memchr(b'\n', &rest[at..]).map_or(rest.len(), |newline| at + newline + 1);
    match decode_line(&rest[start..end]) {
      Ok(event) => {
        if matches!(event["type"].as_str(), Some(WEB_REPLY | WEB_STATUS)) {
          collect_links(&event, link_root, found);
        }
      }
      // One damaged line must not take the search of every page with it.
      Err(error) => {
        tracing::warn!(path = %path.display(), %error, "a chat event line does not parse")
      }
    }
    rest = &rest[end..];
  }
}

fn collect_links(value: &Value, link_root: &str, found: &mut HashSet<String>) {
  match value {
    Value::String(text) => links_in(text, link_root, found),
    Value::Array(items) => items.iter().for_each(|item| collect_links(item, link_root, found)),
    Value::Object(map) => map.values().for_each(|item| collect_links(item, link_root, found)),
    Value::Null | Value::Bool(_) | Value::Number(_) => {}
  }
}

/// Adds the relative path of every page under `link_root` that `text` links through the file server.
fn links_in(text: &str, link_root: &str, found: &mut HashSet<String>) {
  for (start, _) in text.match_indices(FILE_SERVER_ROOT_URL) {
    let token = text[start..]
      .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '?' | '#'))
      .next()
      .unwrap_or_default();
    // Prose may follow a link without a space, so the path ends at its first `.html` that no file-name byte follows.
    let Some(end) = token.match_indices(".html").map(|(at, ext)| at + ext.len()).find(|&end| {
      !token[end..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }) else {
      continue;
    };
    if let Some(relative) = percent_decode_lossy(&token[..end]).strip_prefix(link_root) {
      found.insert(relative.to_owned());
    }
  }
}
