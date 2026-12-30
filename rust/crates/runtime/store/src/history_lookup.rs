//! Streaming lookups over one chat history.
//!
//! A history lookup keeps only matching events. It visits archive lines in place, parses lines of the requested type
//! or id, and releases each file mapping before it opens the next one.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::panic::Location;
use std::path::Path;
#[cfg(any(test, feature = "test-hooks"))]
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use charliebot_core::event_types::{INPUT_DELIVERED, INPUT_EVENT_ID, RUN_ID};
use charliebot_core::io_ledger;
use charliebot_core::logging::STORE_LOG_TARGET;
use charliebot_core::off_worker::off_worker;

use crate::event_types::{ChatEvent, FileIdentity};
use crate::events::visit_file_facts_between;
use crate::file_scan::{FileMatches, open_fact_file, scan_bytes};
pub use crate::history_change::HistoryChangeCheck;
use crate::history_change::{LiveChange, live_change};
use crate::history_version::ArchiveIdentity;
pub use crate::history_version::ChatHistoryVersion;
use crate::hold_timing::Step;
use crate::lock::lock;
use crate::request_probe;
use crate::scan_memo::FactFilter;
use crate::typed_reads::TYPED_READ_CATEGORY;
use crate::{ControlGuard, Store, StoreError, StoreResult};

/// The acquisitions [`Store::lock_with_warm_state`] makes at most.
const LOCK_ROUNDS: usize = 3;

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
  /// Acquire the control lock with the facts of `session_ids` and of their ancestors ready, so the holder reads them
  /// from memory. The facts are made ready before each acquisition. A memo lost in between costs another round, and
  /// after [`LOCK_ROUNDS`] the guard is returned as it is: the holder computes under the lock. A history of a named
  /// session that changed since the first read costs one more round, the second acquisition being kept whatever landed:
  /// a running turn appends without this lock, so waiting for a quiet log would never end.
  pub async fn lock_with_warm_state<F>(
    &self,
    session_ids: &[&str],
    lock: impl Fn() -> F,
  ) -> StoreResult<ControlGuard>
  where
    F: Future<Output = StoreResult<ControlGuard>>,
  {
    let versions = || {
      session_ids
        .iter()
        .map(|id| self.chat_history_version_sync(id))
        .collect::<StoreResult<Vec<_>>>()
    };
    let seen = versions()?;
    let mut ready = self.with_ancestors(session_ids);
    let mut round = 1;
    loop {
      // A session whose facts do not fold has nothing to keep ready: the holder meets the error where it reads them.
      ready.retain(|id| self.warm_node_state(id).is_ok());
      let guard = lock().await?;
      #[cfg(any(test, feature = "test-hooks"))]
      {
        let hook =
          self.warm_lock_hook.lock().expect("warm lock hook mutex is not poisoned").clone();
        if let Some(hook) = hook {
          hook(self);
        }
      }
      let appended = round == 1 && versions()? != seen;
      let lost =
        ready.iter().filter(|id| !matches!(self.facts_in_memory(id), Ok(true))).collect::<Vec<_>>();
      if round == LOCK_ROUNDS && !lost.is_empty() {
        tracing::warn!(target: STORE_LOG_TARGET, session_ids = ?lost, "control_lock_facts_not_in_memory");
      }
      if round == LOCK_ROUNDS || (!appended && lost.is_empty()) {
        return Ok(guard);
      }
      guard.release().await?;
      round += 1;
    }
  }

  /// [`Store::control_lock`] through [`Store::lock_with_warm_state`], for a holder that reads the facts of
  /// `session_ids`. The lock records the caller's position.
  #[track_caller]
  pub fn control_lock_with_facts<'a>(
    &'a self,
    session_ids: &'a [&'a str],
  ) -> impl Future<Output = StoreResult<ControlGuard>> + Send + 'a {
    let caller = Location::caller();
    self.lock_with_warm_state(session_ids, move || {
      let lock = self.control.queue(caller, false);
      async move { Ok(lock.await) }
    })
  }

  #[cfg(any(test, feature = "test-hooks"))]
  pub fn set_warm_lock_hook_for_test(&self, hook: impl Fn(&Store) + Send + Sync + 'static) {
    *self.warm_lock_hook.lock().expect("warm lock hook mutex is not poisoned") =
      Some(Arc::new(hook));
  }

  /// Lose the session's memoized facts, as a failed sync does to every session.
  #[cfg(any(test, feature = "test-hooks"))]
  pub fn drop_node_facts_for_test(&self, session_id: &str) {
    self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .remove(session_id);
  }

  /// `session_ids` and their ancestors, read from the metadata: the tree index may still be building, which a user's
  /// send does not wait for.
  fn with_ancestors(&self, session_ids: &[&str]) -> Vec<String> {
    let mut all = session_ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let mut next = 0;
    while next < all.len() {
      // Metadata that cannot be read names no parent here; the holder's own read of it reports the error.
      let parent =
        self.read_metadata_fresh(&all[next]).ok().flatten().and_then(|meta| meta.task_parent_id);
      if let Some(parent) = parent
        && !all.contains(&parent)
      {
        all.push(parent);
      }
      next += 1;
    }
    all
  }

  /// Resolve a replay before taking the lock. A concurrent append can supply a missing id,
  /// but cannot displace the first match. A rewrite requires another unlocked lookup.
  pub async fn lock_with_stored_event<F>(
    &self,
    session_id: &str,
    id: Option<&str>,
    lock: impl Fn() -> F,
  ) -> StoreResult<(ControlGuard, Option<ChatEvent>)>
  where
    F: Future<Output = StoreResult<ControlGuard>>,
  {
    let Some(id) = id else { return Ok((lock().await?, None)) };
    loop {
      let version = self.chat_history_version_sync(session_id);
      let stored = self.stored_event_sync(session_id, id);
      let guard = lock().await?;
      let (Ok(version), Ok(stored)) = (version, stored) else {
        return Ok((guard, self.stored_event_sync(session_id, id)?));
      };
      match self.chat_event_by_id_since_sync(session_id, id, &version)? {
        SuffixEvent::Absent => return Ok((guard, stored)),
        SuffixEvent::Found(event) => return Ok((guard, stored.or(Some(event)))),
        SuffixEvent::Unreadable => guard.release().await?,
      }
    }
  }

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
    let _step = self.hold_step(Step::EventLookup);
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
    let _step = self.hold_step(Step::EventLookup);
    let facts = self.node_facts(session_id)?;
    Ok(facts.task()?.events_by_id.contains_key(event_id))
  }

  /// Whether the session's archived and live history holds an event with `event_id`, asked for presence alone. The
  /// index answers without reading the files, also for an event it keeps as id and type: `stored_event_sync` scans the
  /// archives and the live log for that event's content, which a presence check does not need. A history whose task
  /// facts do not fold gives `stored_event_sync`'s answer: it warns and scans the files, where `contains_event_id_sync`
  /// would fail.
  pub fn stored_event_present_sync(&self, session_id: &str, event_id: &str) -> StoreResult<bool> {
    let _step = self.hold_step(Step::EventLookup);
    let facts = self.node_facts(session_id)?;
    match facts.task() {
      Ok(task) => Ok(task.events_by_id.contains_key(event_id)),
      Err(_) => Ok(self.stored_event_sync(session_id, event_id)?.is_some()),
    }
  }

  /// [`Store::stored_event_sync`] for each of `event_ids`: the events that the history holds, by id.
  pub fn stored_events_sync(
    &self,
    session_id: &str,
    event_ids: &[String],
  ) -> StoreResult<HashMap<String, ChatEvent>> {
    let mut found = HashMap::new();
    for event_id in event_ids {
      if let Some(event) = self.stored_event_sync(session_id, event_id)? {
        found.insert(event_id.clone(), event);
      }
    }
    Ok(found)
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
  /// the log. The check mirrors `live_history`'s warm branch.
  pub fn has_cached_live_events(&self, session_id: &str) -> bool {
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
    self.chat_facts_matching_sync(session_id, types, |_| true)
  }

  /// [`Store::chat_facts_of_types_sync`], less the events that `filter` rejects. A caller that reads few events of a
  /// type that holds large lines names its condition here, so the kept scan stays small.
  pub fn chat_facts_matching_sync(
    &self,
    session_id: &str,
    types: &[&str],
    filter: FactFilter,
  ) -> StoreResult<Vec<ChatEvent>> {
    self.chat_facts_sync(session_id, types, &[], filter)
  }

  /// [`Store::chat_facts_of_types_sync`] for a reader that uses only the place and `type` of each event of a type in
  /// `bare`: such an event may hold nothing but its `id` and `type`.
  pub fn chat_facts_with_bare_sync(
    &self,
    session_id: &str,
    types: &[&str],
    bare: &[&str],
  ) -> StoreResult<Vec<ChatEvent>> {
    self.chat_facts_sync(session_id, types, bare, |_| true)
  }

  fn chat_facts_sync(
    &self,
    session_id: &str,
    types: &[&str],
    bare: &[&str],
    filter: FactFilter,
  ) -> StoreResult<Vec<ChatEvent>> {
    io_ledger::measured(TYPED_READ_CATEGORY, || {
      self.chat_facts_unaccounted(session_id, types, bare, filter)
    })
  }

  fn chat_facts_unaccounted(
    &self,
    session_id: &str,
    types: &[&str],
    bare: &[&str],
    filter: FactFilter,
  ) -> StoreResult<Vec<ChatEvent>> {
    if types.is_empty() {
      return Err(StoreError::new("a history fact lookup needs at least one event type"));
    }
    let started = Instant::now();
    if let Some(events) =
      off_worker(|| self.facts_from_checkpoint(session_id, types, bare, filter, true))?
    {
      self.log_slow_typed_read(session_id, types, started, true)?;
      return Ok(events);
    }
    let archives = self.archive_paths(session_id)?;
    let archive_offset = self.read_archive_offset(session_id)?;
    let mut archived_lines = 0;
    let mut scans = Vec::new();
    for path in archives.iter() {
      if archived_lines >= archive_offset {
        break;
      }
      let scan = self.scan_memo.scan(path, types, filter)?;
      archived_lines += scan.event_lines;
      scans.push(scan);
    }
    let mut events = Vec::new();
    visit_archive_prefix(archive_offset, scans, |event| events.push(event));
    let live = self.scan_memo.scan(&self.chat_events_path(session_id), types, filter)?;
    events.extend(chronological(live).into_iter().map(|(_, event)| event));
    self.log_slow_typed_read(session_id, types, started, false)?;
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
    let mut found = HashMap::new();
    for event in self.chat_facts_of_types_sync(session_id, &[INPUT_DELIVERED])? {
      if event.get(RUN_ID).and_then(ChatEvent::as_str) == Some(run_id)
        && let Some(id) = event.get(INPUT_EVENT_ID).and_then(ChatEvent::as_str)
        && wanted.contains(id)
      {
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
    let _step = self.hold_step(Step::EventLookup);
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
  matches: impl Fn(&ChatEvent) -> bool + Sync,
) -> StoreResult<FileMatches> {
  let Some(map) = open_fact_file(path)? else {
    return Ok(FileMatches::default());
  };
  scan_bytes(&map, floor, end, None, types, id_hints, matches)
}

/// Read at most the first `event_limit` nonblank archive lines, so bytes beyond `archive_offset` are never parsed.
fn scan_file_prefix(
  path: &Path,
  event_limit: usize,
  types: Option<&[&str]>,
  id_hints: Option<&[&str]>,
  matches: impl Fn(&ChatEvent) -> bool + Sync,
) -> StoreResult<FileMatches> {
  let Some(map) = open_fact_file(path)? else {
    return Ok(FileMatches::default());
  };
  scan_bytes(&map, 0, map.len() as u64, Some(event_limit), types, id_hints, matches)
}

/// A raw substring can reject only printable ASCII ids that JSON writes without escapes.
fn raw_id_hints<'a>(ids: &HashSet<&'a str>) -> Option<Vec<&'a str>> {
  ids
    .iter()
    .all(|id| id.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\')))
    .then(|| ids.iter().copied().collect())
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

  #[tokio::test]
  async fn an_intervening_append_refreshes_facts_before_reacquiring_the_lock() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "refresh", None, TaskProfile::Manager).await;
    let attempts = std::cell::Cell::new(0);
    let guard = store
      .lock_with_warm_state(&[&node.id], || async {
        // A line lands during every acquisition, as from a running turn.
        attempts.set(attempts.get() + 1);
        let id = format!("race-{}", attempts.get());
        store.append_chat_event(&node.id, json!({"type":"assistant","id":id})).await?;
        Ok(store.control_lock().await)
      })
      .await
      .unwrap();
    assert_eq!(attempts.get(), 2);
    // The first line was folded before the second acquisition, so the read under it folds the last line alone.
    let before = store.history_work();
    assert!(store.stored_event_sync(&node.id, "race-2").unwrap().is_some());
    assert_eq!(store.history_work().folded_events, before.folded_events + 1);
    guard.release().await.unwrap();
  }

  #[tokio::test]
  async fn replay_sees_an_event_appended_before_lock_acquisition() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "suffix", None, TaskProfile::Manager).await;
    let (guard, stored) = store
      .lock_with_stored_event(&node.id, Some("race"), || async {
        store
          .append_chat_event(&node.id, json!({"type":"assistant","id":"race","content":"new"}))
          .await?;
        Ok(store.control_lock().await)
      })
      .await
      .unwrap();
    assert_eq!(stored.unwrap()["content"], "new");
    guard.release().await.unwrap();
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
