//! Streaming lookups over one chat history.
//!
//! A history lookup keeps only matching events. It visits archive lines in place, parses lines of the requested type
//! or id, and releases each file mapping before it opens the next one.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Instant;

use charliebot_core::event_types::{INPUT_DELIVERED, INPUT_EVENT_ID, RUN_ID};
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::off_worker::off_worker;
use memchr::memmem;

use crate::event_state::TYPE_HEAD_PROOF_BYTES;
use crate::event_types::{ChatEvent, FileIdentity};
use crate::events::{open_fact_file, type_head_verdict, visit_file_facts_between};
pub use crate::history_change::HistoryChangeCheck;
use crate::history_change::{LiveChange, live_change};
use crate::history_version::ArchiveIdentity;
pub use crate::history_version::ChatHistoryVersion;
use crate::lock::lock;
use crate::ndjson;
use crate::request_probe;
use crate::{Store, StoreError, StoreResult};

/// One archive scan's physical event count and matching events, each named by its zero-based line position.
struct FileMatches {
  event_lines: usize,
  matches: Vec<(usize, ChatEvent)>,
}

/// What a read of one event in the history since a version found.
pub enum SuffixEvent {
  /// The event is in the history since the version.
  Found(ChatEvent),
  /// The whole lines of the history since the version hold no such event.
  Absent,
  /// The history since the version cannot be read as an appended suffix: the archives changed, or
  /// the live log was replaced or shortened.
  Unreadable,
}

impl Store {
  /// Return selected events in their first-occurrence history order through the task facts' event-id index.
  pub fn chat_events_by_ids_in_history_order_sync(
    &self,
    session_id: &str,
    event_ids: &[String],
  ) -> StoreResult<Vec<ChatEvent>> {
    let wanted = event_ids.iter().cloned().collect::<HashSet<_>>();
    if wanted.is_empty() {
      return Ok(Vec::new());
    }
    let facts = self.node_facts(session_id)?;
    let task = facts.task()?;
    Ok(
      task
        .events_by_id
        .events_in_history_order(&wanted)
        .into_iter()
        .map(|event| event.as_ref().clone())
        .collect(),
    )
  }

  /// The first event with `event_id` in the session's archived and live history, through the task facts' event-id
  /// index.
  ///
  /// A writer asks this under the control lock to find the event that an earlier try of its request stored. Every
  /// session shares that lock, so the answer must not read the archives. Only a match whose content the index does not
  /// keep, and a history whose task facts do not fold, scan the files.
  pub fn stored_event_sync(
    &self,
    session_id: &str,
    event_id: &str,
  ) -> StoreResult<Option<ChatEvent>> {
    let facts = self.node_facts(session_id)?;
    match facts.task() {
      Ok(task) => match task.events_by_id.find_event(event_id) {
        None => Ok(None),
        Some(event) if is_id_and_type(&event) => self.find_event_by_id(session_id, event_id),
        Some(event) => Ok(Some(event.as_ref().clone())),
      },
      Err(error) => {
        tracing::warn!(
          target: STORE_LOG_TARGET,
          session_id,
          %error,
          "event id lookup scans the stored events because task facts could not be folded"
        );
        self.find_event_by_id(session_id, event_id)
      }
    }
  }

  /// Whether the session's archived and live history holds an event with `event_id`, through the task facts' event-id
  /// index. The index names every event id, so the answer parses no archive. A caller that needs the event's content
  /// asks `stored_event_sync`.
  pub fn contains_event_id_sync(&self, session_id: &str, event_id: &str) -> StoreResult<bool> {
    let facts = self.node_facts(session_id)?;
    Ok(facts.task()?.events_by_id.contains_key(event_id))
  }

  /// Whether the session's archived and live history holds an event with `event_id`, asked for presence alone. The
  /// index answers without reading the files, also for an event it keeps as id and type: `stored_event_sync` scans the
  /// archives and the live log for that event's content, which a presence check does not need. A history whose task
  /// facts do not fold gives `stored_event_sync`'s answer: it warns and scans the files, where `contains_event_id_sync`
  /// would fail.
  pub fn stored_event_present_sync(&self, session_id: &str, event_id: &str) -> StoreResult<bool> {
    let facts = self.node_facts(session_id)?;
    match facts.task() {
      Ok(task) => Ok(task.events_by_id.contains_key(event_id)),
      Err(_) => Ok(self.stored_event_sync(session_id, event_id)?.is_some()),
    }
  }

  /// Visit the session's events of the given types, newest first, and return the first value that `visit` returns. The
  /// walk reads back from the end of the live log, so a recent fact costs only the bytes after it.
  pub fn newest_chat_fact_sync<T>(
    &self,
    session_id: &str,
    types: &[&str],
    visit: impl FnMut(ChatEvent) -> Option<T>,
  ) -> StoreResult<Option<T>> {
    let live_end =
      FileIdentity::read(&self.chat_events_path(session_id))?.map_or(0, |identity| identity.size());
    Ok(self.visit_chat_facts_from_end(session_id, types, live_end, visit)?.0)
  }

  /// Whether the session's live event cache holds parsed events, so a caller can fold from memory instead of reading
  /// the log. The check mirrors `live_history`'s warm branch: a session whose history an index load marks reads cold.
  pub fn has_cached_live_events(&self, session_id: &str) -> bool {
    if self.loading_marks.of(session_id).is_some() {
      return false;
    }
    let cache_entry = self.events_cache_entry(session_id);
    let cache = lock(&cache_entry, "session event cache mutex");
    cache.is_some()
  }

  /// The session's live-log events whose type is in `types`, oldest first, read backward from the log's end.
  ///
  /// `visit` sees each kept event newest first and returns true to stop the walk; the events it saw come back in
  /// log order. Only the live log is read — the event fold's domain — so an archived session's answer costs the live
  /// tail alone. The result's second value is the bytes the walk examined, from the log's end down to its lowest byte.
  pub fn live_events_from_end_sync(
    &self,
    session_id: &str,
    types: &[&str],
    mut visit: impl FnMut(&ChatEvent) -> bool,
  ) -> StoreResult<(Vec<ChatEvent>, u64)> {
    request_probe::note(|probe| probe.history_reads += 1);
    off_worker(|| -> StoreResult<(Vec<ChatEvent>, u64)> {
      self.history_fact_walks.fetch_add(1, Ordering::Relaxed);
      let live_path = self.chat_events_path(session_id);
      let live_end = FileIdentity::read(&live_path)?.map_or(0, |identity| identity.size());
      let mut events = Vec::new();
      let mut collect = |event: ChatEvent| {
        let stop = visit(&event);
        events.push(event);
        stop.then_some(())
      };
      let (_, examined) = visit_file_facts_between(&live_path, 0, live_end, types, &mut collect)?;
      #[cfg(test)]
      self.history_fact_walk_live_bytes.fetch_add(examined, Ordering::Relaxed);
      events.reverse();
      Ok((events, examined))
    })
  }

  /// The live-log and archive metadata that name this history snapshot.
  pub fn chat_history_version_sync(&self, session_id: &str) -> StoreResult<ChatHistoryVersion> {
    let archives = self
      .archive_paths(session_id)?
      .iter()
      .map(|path| {
        let metadata = fs::metadata(path).map_err(|error| crate::path_error(path, error))?;
        Ok(ArchiveIdentity {
          name: path
            .file_name()
            .expect("an archive path has a file name")
            .to_string_lossy()
            .into_owned(),
          device: metadata.dev(),
          inode: metadata.ino(),
          size: metadata.size(),
          mtime_seconds: metadata.mtime(),
          mtime_nanoseconds: metadata.mtime_nsec(),
        })
      })
      .collect::<StoreResult<Vec<_>>>()?;
    Ok(ChatHistoryVersion {
      live: FileIdentity::read(&self.chat_events_path(session_id))?,
      archive_offset: self.read_archive_offset(session_id)?,
      archives,
    })
  }

  /// The first event for each requested id, in the same archive-before-live order as the whole-history reader.
  pub fn chat_events_by_ids_sync(
    &self,
    session_id: &str,
    event_ids: &[String],
  ) -> StoreResult<HashMap<String, ChatEvent>> {
    let wanted: HashSet<&str> = event_ids.iter().map(String::as_str).collect();
    if wanted.is_empty() {
      return Ok(HashMap::new());
    }
    let id_hints = raw_id_hints(&wanted);
    let archives = self.archive_paths(session_id)?;
    let archive_offset = self.read_archive_offset(session_id)?;
    let mut archived_lines = 0;
    let mut scans = Vec::new();
    for path in archives.iter() {
      if archived_lines >= archive_offset {
        break;
      }
      let scan = scan_file_prefix(
        path,
        archive_offset - archived_lines,
        None,
        id_hints.as_deref(),
        |event| event_id(event).is_some_and(|id| wanted.contains(id)),
      )?;
      archived_lines += scan.event_lines;
      scans.push(scan);
    }
    let mut found = HashMap::new();
    visit_archive_prefix(archive_offset, scans, |event| {
      if let Some(id) = event_id(&event)
        && wanted.contains(id)
      {
        self.history_work.stored_events_parsed.fetch_add(1, Ordering::Relaxed);
        found.entry(id.to_string()).or_insert(event);
      }
    });
    let live = scan_file(
      &self.chat_events_path(session_id),
      0,
      u64::MAX,
      None,
      id_hints.as_deref(),
      |event| event_id(event).is_some_and(|id| wanted.contains(id)),
    )?;
    for (_, event) in chronological(live) {
      if let Some(id) = event_id(&event)
        && wanted.contains(id)
      {
        self.history_work.stored_events_parsed.fetch_add(1, Ordering::Relaxed);
        found.entry(id.to_string()).or_insert(event);
      }
    }
    Ok(found)
  }

  /// The chat facts of the requested types, in the history's original order.
  pub fn chat_facts_of_types_sync(
    &self,
    session_id: &str,
    types: &[&str],
  ) -> StoreResult<Vec<ChatEvent>> {
    if types.is_empty() {
      return Err(StoreError::new("a history fact lookup needs at least one event type"));
    }
    let started = Instant::now();
    let archives = self.archive_paths(session_id)?;
    let archive_offset = self.read_archive_offset(session_id)?;
    let mut archived_lines = 0;
    let mut scans = Vec::new();
    for path in archives.iter() {
      if archived_lines >= archive_offset {
        break;
      }
      let scan =
        scan_file_prefix(path, archive_offset - archived_lines, Some(types), None, |_| true)?;
      archived_lines += scan.event_lines;
      scans.push(scan);
    }
    let mut events = Vec::new();
    visit_archive_prefix(archive_offset, scans, |event| events.push(event));
    let live =
      scan_file(&self.chat_events_path(session_id), 0, u64::MAX, Some(types), None, |_| true)?;
    events.extend(chronological(live).into_iter().map(|(_, event)| event));
    self.log_slow_typed_read(session_id, types, started)?;
    Ok(events)
  }

  /// The earliest `input_delivered` fact for each selected input in one run.
  pub fn input_deliveries_for_run_sync(
    &self,
    session_id: &str,
    run_id: &str,
    input_ids: &[String],
  ) -> StoreResult<HashMap<String, ChatEvent>> {
    let wanted: HashSet<&str> = input_ids.iter().map(String::as_str).collect();
    if wanted.is_empty() {
      return Ok(HashMap::new());
    }
    let id_hints = raw_id_hints(&wanted);
    let matches_delivery = |event: &ChatEvent| {
      event.get(RUN_ID).and_then(ChatEvent::as_str) == Some(run_id)
        && event
          .get(INPUT_EVENT_ID)
          .and_then(ChatEvent::as_str)
          .is_some_and(|id| wanted.contains(id))
    };
    let archives = self.archive_paths(session_id)?;
    let archive_offset = self.read_archive_offset(session_id)?;
    let mut archived_lines = 0;
    let mut scans = Vec::new();
    for path in archives.iter() {
      if archived_lines >= archive_offset {
        break;
      }
      let scan = scan_file_prefix(
        path,
        archive_offset - archived_lines,
        Some(&[INPUT_DELIVERED]),
        id_hints.as_deref(),
        matches_delivery,
      )?;
      archived_lines += scan.event_lines;
      scans.push(scan);
    }
    let mut found = HashMap::new();
    visit_archive_prefix(archive_offset, scans, |event| {
      if let Some(id) = event.get(INPUT_EVENT_ID).and_then(ChatEvent::as_str) {
        found.entry(id.to_string()).or_insert(event);
      }
    });
    let live = scan_file(
      &self.chat_events_path(session_id),
      0,
      u64::MAX,
      Some(&[INPUT_DELIVERED]),
      id_hints.as_deref(),
      matches_delivery,
    )?;
    for (_, event) in chronological(live) {
      if let Some(id) = event.get(INPUT_EVENT_ID).and_then(ChatEvent::as_str) {
        found.entry(id.to_string()).or_insert(event);
      }
    }
    Ok(found)
  }

  /// Find a request event appended after `version`, reading only the appended live-log suffix and
  /// never the whole history. Only whole lines are read: a line that the suffix starts inside is
  /// read from its start, and a line that the suffix ends inside is left out until it is whole.
  /// Archive changes and a replaced or shortened live log are `Unreadable`, so the caller searches
  /// the whole history outside the control lock.
  pub fn chat_event_by_id_since_sync(
    &self,
    session_id: &str,
    target_id: &str,
    version: &ChatHistoryVersion,
  ) -> StoreResult<SuffixEvent> {
    let current = self.chat_history_version_sync(session_id)?;
    if current.archive_offset != version.archive_offset || current.archives != version.archives {
      return Ok(SuffixEvent::Unreadable);
    }
    let (floor, end) = match live_change(version.live, current.live) {
      LiveChange::Unchanged => return Ok(SuffixEvent::Absent),
      LiveChange::Appended { floor, end } => (floor, end),
      LiveChange::Replaced => return Ok(SuffixEvent::Unreadable),
    };
    let Some(map) = open_fact_file(&self.chat_events_path(session_id))? else {
      return Ok(SuffixEvent::Unreadable);
    };
    let floor = usize::try_from(floor).expect("a mapped file offset fits in usize");
    let end = usize::try_from(end).expect("a mapped file offset fits in usize");
    if map.len() < end {
      return Ok(SuffixEvent::Unreadable);
    }
    // The bytes of the whole lines that the suffix holds: the line that holds `floor` starts at or
    // before it, and the last newline before `end` closes the last whole line.
    let start = map[..floor].iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
    let stop = map[..end].iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
    if stop <= start {
      return Ok(SuffixEvent::Absent);
    }
    let start = u64::try_from(start).expect("a mapped file offset fits in u64");
    let stop = u64::try_from(stop).expect("a mapped file offset fits in u64");
    let scan = scan_bytes(&map, start, stop, None, None, Some(&[target_id]), |event| {
      event_id(event) == Some(target_id)
    })?;
    Ok(
      chronological(scan)
        .into_iter()
        .next()
        .map_or(SuffixEvent::Absent, |(_, event)| SuffixEvent::Found(event)),
    )
  }
}

impl Store {
  /// Find the first event with `id` in archived and live history without materializing all events.
  pub fn find_event_by_id(
    &self,
    session_id: &str,
    event_id: &str,
  ) -> StoreResult<Option<ChatEvent>> {
    Ok(self.chat_events_by_ids_sync(session_id, &[event_id.to_string()])?.remove(event_id))
  }
}

/// Read one file, parsing only lines that match `types` and `matches`.
fn scan_file(
  path: &Path,
  floor: u64,
  end: u64,
  types: Option<&[&str]>,
  id_hints: Option<&[&str]>,
  matches: impl FnMut(&ChatEvent) -> bool,
) -> StoreResult<FileMatches> {
  let Some(map) = open_fact_file(path)? else {
    return Ok(FileMatches { event_lines: 0, matches: Vec::new() });
  };
  scan_bytes(&map, floor, end, None, types, id_hints, matches)
}

/// Read at most the first `event_limit` nonblank archive lines, so bytes beyond `archive_offset` are never parsed.
fn scan_file_prefix(
  path: &Path,
  event_limit: usize,
  types: Option<&[&str]>,
  id_hints: Option<&[&str]>,
  matches: impl FnMut(&ChatEvent) -> bool,
) -> StoreResult<FileMatches> {
  let Some(map) = open_fact_file(path)? else {
    return Ok(FileMatches { event_lines: 0, matches: Vec::new() });
  };
  scan_bytes(&map, 0, map.len() as u64, Some(event_limit), types, id_hints, matches)
}

fn scan_bytes(
  bytes: &[u8],
  floor: u64,
  end: u64,
  event_limit: Option<usize>,
  types: Option<&[&str]>,
  id_hints: Option<&[&str]>,
  mut matches: impl FnMut(&ChatEvent) -> bool,
) -> StoreResult<FileMatches> {
  let floor =
    usize::try_from(floor.min(bytes.len() as u64)).expect("a mapped file offset fits in usize");
  let end =
    usize::try_from(end.min(bytes.len() as u64)).expect("a mapped file offset fits in usize");
  let id_hints = id_hints.map(IdHints::new);
  let mut event_lines = 0;
  let mut found = Vec::new();
  let mut start = floor;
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
    let Some(event) = ndjson::parse_line_compact(line) else { continue };
    if types.is_some_and(|types| {
      !types.contains(&event.get("type").and_then(ChatEvent::as_str).unwrap_or(""))
    }) {
      continue;
    }
    if matches(&event) {
      found.push((line_index, event));
    }
  }
  Ok(FileMatches { event_lines, matches: found })
}

/// A raw substring can reject only printable ASCII ids that JSON writes without escapes.
fn raw_id_hints<'a>(ids: &HashSet<&'a str>) -> Option<Vec<&'a str>> {
  ids
    .iter()
    .all(|id| id.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\')))
    .then(|| ids.iter().copied().collect())
}

/// The raw-text test that skips the parse of a line holding none of the wanted ids. A scan reads logs of hundreds of
/// megabytes, so the usual answer comes from one substring search per id. Only a line with an escape that can spell an
/// id byte pays for the byte-by-byte decode.
struct IdHints<'a> {
  ids: Vec<(&'a str, memmem::Finder<'a>)>,
}

impl<'a> IdHints<'a> {
  fn new(ids: &[&'a str]) -> Self {
    Self { ids: ids.iter().map(|id| (*id, memmem::Finder::new(id.as_bytes()))).collect() }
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

/// The archive facts inside `archive_offset`, in history order. The offset counts nonblank archived events.
fn visit_archive_prefix(
  archive_offset: usize,
  scans: Vec<FileMatches>,
  mut visit: impl FnMut(ChatEvent),
) {
  let mut indexed = Vec::new();
  let mut global_line = 0;
  for scan in scans {
    let included = archive_offset.saturating_sub(global_line).min(scan.event_lines);
    for (line, event) in scan.matches {
      if line < included {
        indexed.push((global_line + line, event));
      }
    }
    global_line += scan.event_lines;
  }
  indexed.sort_by_key(|(line, _)| *line);
  for (_, event) in indexed {
    visit(event);
  }
}

/// A file's matching events in chronological order, each paired with its line position.
fn chronological(scan: FileMatches) -> Vec<(usize, ChatEvent)> {
  let mut matches = scan.matches;
  matches.sort_by_key(|(line, _)| *line);
  matches
}

/// Whether the event holds only `id` and `type`, the form in which the index keeps a chat-content event
/// (`fact_scan`).
fn is_id_and_type(event: &ChatEvent) -> bool {
  matches!(event, ChatEvent::Object(entries) if entries.len() == 2) && event.get("type").is_some()
}

fn event_id(event: &ChatEvent) -> Option<&str> {
  event.get("id").and_then(ChatEvent::as_str)
}

#[cfg(test)]
mod tests {
  use std::fs::OpenOptions;
  use std::io::Write;

  use serde_json::json;

  use super::*;
  use crate::event_types::stored_form;
  use crate::metadata::{TaskProfile, UtcDateTime};
  use crate::task_tree::tests::{create_node, make_store};

  #[test]
  fn raw_id_hint_matches_json_escaped_ascii() {
    assert!(line_contains(br#"{"id":"abc\/def\u0031"}"#, b"abc/def1"));
    assert!(!line_contains(br#"{"id":"abc\/def\u0031"}"#, b"abc/def2"));
  }

  #[tokio::test]
  async fn history_lookups_match_the_archive_prefix_and_live_log() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-lookup", None, TaskProfile::Manager).await;
    let archived = store
      .append_chat_event(
        &node.id,
        json!({"id": "archived-close", "type": "task_closed", "outcome": "failed"}),
      )
      .await
      .unwrap();
    let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    let archive = store.archive_events_before(&node.id, far_future).await.unwrap().unwrap();
    let live = store
      .append_chat_event(&node.id, json!({"id": "live-close", "type": "task_closed"}))
      .await
      .unwrap();
    let escaped_id = "quote\" slash\\ and\nnewline";
    let escaped = store
      .append_chat_event(&node.id, json!({"id": escaped_id, "type": "task_closed"}))
      .await
      .unwrap();
    let mut stale = OpenOptions::new().append(true).open(&archive).unwrap();
    writeln!(stale, "{{\"id\":\"stale-close\",\"type\":\"task_closed\"}}").unwrap();
    drop(stale);

    let full = store.load_all_facts(&node.id).unwrap();
    let wanted = vec![
      "archived-close".to_string(),
      "stale-close".to_string(),
      "live-close".to_string(),
      escaped_id.to_string(),
    ];
    let found = store.chat_events_by_ids_sync(&node.id, &wanted).unwrap();
    // The lookups answer the stored lines, so the appended events compare without their read-time index stamps.
    assert_eq!(found.get("archived-close"), Some(&stored_form(&archived)));
    assert_eq!(found.get("live-close"), Some(&stored_form(&live)));
    assert_eq!(found.get(escaped_id), Some(&stored_form(&escaped)), "JSON-escaped ids still match");
    assert!(!found.contains_key("stale-close"), "an event beyond archive_offset is not in history");
    let prefix = scan_file_prefix(&archive, 2, Some(&["task_closed"]), None, |_| true).unwrap();
    assert_eq!(prefix.event_lines, 2, "the scanner stops at the archived prefix");
    assert_eq!(prefix.matches.len(), 1, "stale archive suffix lines are not parsed into matches");
    let expected = full
      .into_iter()
      .filter(|event| event.get("type").and_then(ChatEvent::as_str) == Some("task_closed"))
      .collect::<Vec<_>>();
    assert_eq!(store.chat_facts_of_types_sync(&node.id, &["task_closed"]).unwrap(), expected);
  }

  #[tokio::test]
  async fn indexed_selection_returns_first_events_in_history_order_from_a_checkpoint() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-index-order", None, TaskProfile::Manager).await;
    let first_z = store
      .append_chat_event(&node.id, json!({"id": "input-z", "type": "user", "content": "first z"}))
      .await
      .unwrap();
    let input_a = store
      .append_chat_event(&node.id, json!({"id": "input-a", "type": "user", "content": "a"}))
      .await
      .unwrap();
    store
      .append_chat_event(
        &node.id,
        json!({"id": "input-z", "type": "user", "content": "duplicate z"}),
      )
      .await
      .unwrap();
    let scan = store.scan_live_facts(&node.id).unwrap().expect("the history scan completes");
    assert!(store.seal_scanned_facts(&node.id, &scan).unwrap());
    store.evict_recovery_history(&node.id);
    let tail = store
      .append_chat_event(&node.id, json!({"id": "input-tail", "type": "user", "content": "tail"}))
      .await
      .unwrap();
    store.evict_recovery_history(&node.id);
    let before = store.history_work();

    let events = store
      .chat_events_by_ids_in_history_order_sync(
        &node.id,
        &["input-tail".to_string(), "input-a".to_string(), "input-z".to_string()],
      )
      .unwrap();

    assert_eq!(events, [stored_form(&first_z), stored_form(&input_a), stored_form(&tail)]);
    let after = store.history_work();
    assert_eq!(
      after.file_reads - before.file_reads,
      0,
      "indexed selection reads no whole chat log"
    );
    assert_eq!(after.full_folds - before.full_folds, 0, "indexed selection uses the sealed facts");
    assert_eq!(
      after.event_history_views - before.event_history_views,
      0,
      "indexed selection creates no event view"
    );
  }

  #[tokio::test]
  async fn history_version_append_serializes_the_replay_check_with_the_append() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-append", None, TaskProfile::Manager).await;
    let version = store.chat_history_version_sync(&node.id).unwrap();

    let (first, second) = tokio::join!(
      store.append_chat_event_if_history_version(
        &node.id,
        json!({"id": "request-one", "type": "web_reply"}),
        &version,
      ),
      store.append_chat_event_if_history_version(
        &node.id,
        json!({"id": "request-two", "type": "web_reply"}),
        &version,
      ),
    );

    assert_eq!(usize::from(first.unwrap().is_some()) + usize::from(second.unwrap().is_some()), 1);
  }

  #[tokio::test]
  async fn live_events_from_end_sync_returns_the_kept_tail_in_log_order() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "tail-events", None, TaskProfile::Manager).await;
    for index in 0..6 {
      let event_type = if index % 2 == 0 { "user" } else { "assistant" };
      store
        .append_chat_event(&node.id, json!({"type": event_type, "id": format!("e{index}")}))
        .await
        .unwrap();
    }
    store.load_chat_events_shared_sync(&node.id).unwrap();
    assert!(store.has_cached_live_events(&node.id));
    store.clear_chat_events_cache(&node.id);
    assert!(!store.has_cached_live_events(&node.id));

    // The visitor sees the two newest `user` events, newest first, and stops the walk there.
    let mut visited = Vec::new();
    let (events, examined) = store
      .live_events_from_end_sync(&node.id, &["user"], |event| {
        visited.push(event.get("id").and_then(ChatEvent::as_str).unwrap().to_string());
        visited.len() >= 2
      })
      .unwrap();
    assert_eq!(visited, ["e4", "e2"]);
    let kept: Vec<&str> =
      events.iter().map(|event| event.get("id").and_then(ChatEvent::as_str).unwrap()).collect();
    assert_eq!(kept, ["e2", "e4"], "the kept events come back in log order");
    let size = std::fs::metadata(store.chat_events_path(&node.id)).unwrap().len();
    assert!(examined > 0 && examined <= size, "examined {examined} of {size}");

    // A visitor that never stops collects every kept event, oldest first.
    let (events, _) = store.live_events_from_end_sync(&node.id, &["user"], |_| false).unwrap();
    let kept: Vec<&str> =
      events.iter().map(|event| event.get("id").and_then(ChatEvent::as_str).unwrap()).collect();
    assert_eq!(kept, ["e0", "e2", "e4"]);
  }
}
