//! Task facts and cache records shared by Store and task-tree logic.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::CString;
use std::ops::Index;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use charliebot_core::fsutil::FileBytes;
use charliebot_core::text_repr::sha256_hex;
use imbl::Vector;
#[cfg(test)]
use memchr::memmem::Finder;

use crate::compact::{CompactValue, ParseKeys};
use crate::event_types::{ChatEvent, FileIdentity, SharedChatEvent};
use crate::log_prefix::LogPrefix;
use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::run_facts::RunFacts;
use crate::waiting_clicks::ClickRecord;
use crate::{StoreError, StoreResult};

/// The task lifecycle folded from a node's durable event history.
pub type TaskState = String;

/// A fact snapshot used by tree, gate, and pending-input readers.
///
/// A holder of the control lock copies it to fold a newly landed line, so the collections that grow with every input,
/// run or event are persistent ones: a copy shares them.
#[derive(Clone, Debug)]
pub struct TaskFacts {
  pub task_state: TaskState,
  pub run_outcomes: imbl::HashMap<String, String>,
  #[doc(hidden)]
  pub run_outcome_string_none_ids: imbl::HashSet<String>,
  pub run_finish_positions: imbl::HashMap<String, usize>,
  pub confirmed_input_ids: imbl::HashSet<String>,
  pub input_candidates: Vector<SharedChatEvent>,
  /// The string ids of the events `input_candidates` holds, kept so a reader asks membership without a walk.
  pub candidate_ids: imbl::HashSet<String>,
  pub imported_pending_ids: HashSet<String>,
  pub boundary_index: Option<usize>,
  pub boundary_open: bool,
  pub close_events: Vec<SharedChatEvent>,
  pub close_requests: Vec<SharedChatEvent>,
  /// Whether a web reply of the session linked a page or document ([`crate::handed_page`]).
  pub page_handed_over: bool,
  /// Whether the user sent a message after the first such reply.
  pub user_spoke_after_page: bool,
  /// The request id of every `task_close_requested` line. Unlike `close_requests`, it keeps a line whose id repeats and a
  /// line before a clone start, as a scan of the raw history does.
  pub close_request_ids: imbl::HashSet<String>,
  /// The first `task_closed` line of each request id, over the same lines as `close_request_ids`.
  pub first_close_by_request: imbl::HashMap<String, SharedChatEvent>,
  pub delivered_reports: imbl::HashSet<(String, String)>,
  /// The session's own artifact pages that its web replies and web statuses link, as paths relative to its
  /// `artifacts` directory ([`crate::page_links`]).
  pub linked_pages: BTreeSet<String>,
  /// The click record of each Waiting on you item the user clicked and that is still on the list: one per item.
  pub clicked: Vec<ClickRecord>,
  /// The events that may record a model switch of the main conversation, oldest first: the newest one per pair of
  /// models or backends ([`crate::model_switch_events`]).
  pub model_switches: Vec<SharedChatEvent>,
  pub events_by_id: EventIdIndex,
  pub covered: usize,
}

/// The time and actor that the newest `task_closed` fact records. A field the fact lacks is None.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LatestClose {
  pub at: Option<String>,
  pub actor: Option<String>,
}

impl TaskFacts {
  /// Read the newest `task_closed` fact. Both fields are None when the history holds no close.
  pub(crate) fn latest_close(&self) -> LatestClose {
    let Some(close) = self.close_events.last() else { return LatestClose::default() };
    let text = |field: &str| close.get(field).and_then(CompactValue::as_str).map(str::to_string);
    LatestClose { at: text("timestamp"), actor: text(crate::control_events::ACTOR_FIELD) }
  }
}

/// Insertion-ordered references to events, indexed by a content hash so the index does not duplicate each event id.
///
/// A checkpoint answers most of an index without parsing it. [`EventIdIndex::from_prefix`] keeps the checkpoint's
/// event lines and the hash table that points into them, so a membership test costs a binary search and one line's
/// parse. The whole prefix is parsed only when a reader needs a reference to each event
/// ([`EventIdIndex::values`], [`EventIdIndex::iter`], [`EventIdIndex::get`] and the `Index` form). A boot that folds a
/// checkpoint plus a small appended tail never pays for the covered history.
#[derive(Clone, Debug, Default)]
pub struct EventIdIndex {
  pub(crate) by_hash: imbl::HashMap<u64, EventIdBucket>,
  ordered: Vector<SharedChatEvent>,
  /// The checkpoint's covered events, unparsed until a reader asks for them by reference.
  prefix: Option<Arc<PrefixIndex>>,
  /// The prefix's events, parsed on the first reference-based read.
  materialized: OnceLock<Arc<Vec<SharedChatEvent>>>,
}

#[derive(Clone, Debug)]
pub(crate) struct EventIdBucket {
  first: usize,
  collisions: Option<Vec<usize>>,
}

/// One checkpoint line decoded to the value the fold keeps. The checkpoint writer owns the line format, so it hands
/// its decoder to the readers instead of either reader depending on the other.
pub(crate) type LineDecoder = fn(&[u8], &ParseKeys) -> Option<CompactValue>;

/// One checkpoint's event lines and the sorted `(id hash, line offset)` table that points into them.
#[derive(Debug)]
pub(crate) struct PrefixIndex {
  pub(crate) bytes: Arc<FileBytes>,
  /// The event lines, one per kept event in insertion order.
  pub(crate) lines_start: usize,
  pub(crate) lines_end: usize,
  /// The table: `events` entries of a little-endian `u64` hash and `u32` line offset, sorted by hash then offset.
  pub(crate) table_start: usize,
  pub(crate) events: usize,
  /// The checkpoint line format's decoder, supplied by the scan that read the file.
  pub(crate) decode: LineDecoder,
}

impl PrefixIndex {
  /// The line a table entry at `entry` points at.
  fn line_at(&self, entry: usize) -> &[u8] {
    let at = self.table_start + entry * ENTRY_BYTES;
    let offset = u32::from_le_bytes(
      self.bytes[at + 8..at + 12].try_into().expect("a table entry holds four offset bytes"),
    );
    let start = self.lines_start + offset as usize;
    let end = self.bytes[start..]
      .iter()
      .position(|byte| *byte == b'\n')
      .map_or(self.lines_end, |at| start + at);
    &self.bytes[start..end]
  }

  /// The table entry at `at`, or `None` past the last one.
  fn entry(&self, at: usize) -> Option<(u64, usize)> {
    if at >= self.events {
      return None;
    }
    let offset = self.table_start + at * ENTRY_BYTES;
    let hash = u64::from_le_bytes(
      self.bytes[offset..offset + 8].try_into().expect("a table entry holds a hash"),
    );
    Some((hash, at))
  }

  /// The first table entry whose hash is at least `hash`.
  fn lower_bound(&self, hash: u64) -> usize {
    let (mut low, mut high) = (0, self.events);
    while low < high {
      let middle = (low + high) / 2;
      match self.entry(middle) {
        Some((value, _)) if value < hash => low = middle + 1,
        _ => high = middle,
      }
    }
    low
  }

  /// Whether the prefix holds an event with this id, answered from the table and one matching line.
  pub(crate) fn contains_id(&self, id: &str) -> bool {
    self.find(id).is_some()
  }

  /// The table's `(id hash, line offset)` entries in their stored order: sorted by hash, then offset.
  pub(crate) fn table_entries(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
    (0..self.events).map(move |entry| {
      let at = self.table_start + entry * ENTRY_BYTES;
      let hash =
        u64::from_le_bytes(self.bytes[at..at + 8].try_into().expect("a table entry holds a hash"));
      let offset = u32::from_le_bytes(
        self.bytes[at + 8..at + 12].try_into().expect("a table entry holds an offset"),
      );
      (hash, offset)
    })
  }

  /// The event whose id is `id`, found through the table without parsing the other lines.
  fn find(&self, id: &str) -> Option<SharedChatEvent> {
    self.find_with_offset(id).map(|(_, event)| event)
  }

  /// The event whose id is `id`, with its position in the checkpoint's ordered lines.
  fn find_with_offset(&self, id: &str) -> Option<(usize, SharedChatEvent)> {
    let hash = event_id_hash(id);
    let mut at = self.lower_bound(hash);
    while let Some((value, entry)) = self.entry(at) {
      if value != hash {
        return None;
      }
      let event = self.decode_line(self.line_at(entry), &ParseKeys::default())?;
      if event.get("id").and_then(CompactValue::as_str) == Some(id) {
        let offset = self.line_offset(entry);
        return Some((offset, Arc::new(event)));
      }
      at += 1;
    }
    None
  }

  /// The last `count` indexed events of the prefix, in history order. The scan walks the lines back from the
  /// end and stops once `count` events whose table entry names this line are found, so only the lines that can
  /// hold them are decoded and the prefix stays unparsed.
  fn indexed_tail(&self, count: usize) -> Vec<SharedChatEvent> {
    let lines = &self.bytes[self.lines_start..self.lines_end];
    let keys = ParseKeys::default();
    let mut found: Vec<SharedChatEvent> = Vec::with_capacity(count);
    let mut end = lines.len();
    while end > 0 && found.len() < count {
      let content_end = if lines[end - 1] == b'\n' { end - 1 } else { end };
      let start = memchr::memrchr(b'\n', &lines[..content_end]).map_or(0, |at| at + 1);
      if let Some(event) = self.decode_line(&lines[start..content_end], &keys)
        && let Some(id) = event.get("id").and_then(CompactValue::as_str)
        // The index holds the first event of each id, so a later line that repeats the id is not an indexed event.
        && self.find_with_offset(id).is_some_and(|(offset, _)| offset == start)
      {
        found.push(Arc::new(event));
      }
      end = start;
    }
    found.reverse();
    found
  }

  /// One stored line through the checkpoint's decoder.
  fn decode_line(&self, line: &[u8], keys: &ParseKeys) -> Option<ChatEvent> {
    #[cfg(test)]
    crate::state_messages::work::add(|work| work.lines_decoded += 1);
    (self.decode)(line, keys)
  }

  /// The indexed events whose stored line contains `text`, in history order. Only the matching lines are parsed.
  #[cfg(test)]
  fn events_containing(&self, text: &str) -> Vec<SharedChatEvent> {
    let lines = &self.bytes[self.lines_start..self.lines_end];
    let finder = Finder::new(text);
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = finder.find(&lines[from..]).map(|at| from + at) {
      let start = memchr::memrchr(b'\n', &lines[..at]).map_or(0, |newline| newline + 1);
      let end = memchr::memchr(b'\n', &lines[at..]).map_or(lines.len(), |newline| at + newline);
      if let Some(event) = self.decode_line(&lines[start..end], &ParseKeys::default())
        && let Some(id) = event.get("id").and_then(CompactValue::as_str)
        // The index holds the first event of each id, so a later line that repeats the id is not an indexed event.
        && self.find_with_offset(id).is_some_and(|(offset, _)| offset == start)
      {
        found.push(Arc::new(event));
      }
      from = end;
    }
    found
  }

  /// Each covered line decoded in order and handed over; the decoded value drops with the visit, so a walk of the
  /// whole prefix stays bounded. A line the decoder refuses is skipped, as the index build skips it.
  pub(crate) fn for_each(&self, mut visit: impl FnMut(CompactValue)) {
    let bytes = &self.bytes[self.lines_start..self.lines_end];
    let keys = ParseKeys::default();
    let mut start = 0;
    for boundary in memchr::memchr_iter(b'\n', bytes) {
      if let Some(event) = self.decode_line(&bytes[start..boundary], &keys) {
        visit(event);
      }
      start = boundary + 1;
    }
    if start < bytes.len()
      && let Some(event) = self.decode_line(&bytes[start..], &keys)
    {
      visit(event);
    }
  }

  /// The byte offset of one table entry's line in the checkpoint's ordered lines.
  fn line_offset(&self, entry: usize) -> usize {
    let at = self.table_start + entry * ENTRY_BYTES;
    u32::from_le_bytes(
      self.bytes[at + 8..at + 12].try_into().expect("a table entry holds four offset bytes"),
    ) as usize
  }
}

/// One table entry's byte length.
const ENTRY_BYTES: usize = 12;

impl EventIdIndex {
  pub fn len(&self) -> usize {
    self.prefix.as_ref().map_or(0, |prefix| prefix.events) + self.ordered.len()
  }

  /// The indexed events at places `[from, len())`, in history order. A `from` inside the checkpoint's
  /// covered lines is reached by scanning those lines back from the end — only the lines that can hold
  /// the events are decoded, and the prefix stays unparsed.
  pub(crate) fn events_from(&self, from: usize) -> Vec<SharedChatEvent> {
    let prefix_events = self.prefix.as_ref().map_or(0, |prefix| prefix.events);
    let total = self.len();
    let from = from.min(total);
    let mut events = Vec::with_capacity(total - from);
    if from < prefix_events
      && let Some(prefix) = self.prefix.as_ref()
    {
      events.extend(prefix.indexed_tail(prefix_events - from));
    }
    for place in from.max(prefix_events)..total {
      events.push(Arc::clone(&self.ordered[place - prefix_events]));
    }
    events
  }

  /// `event_id_hash` of the last indexed event's id, or 0 when the index is empty.
  pub(crate) fn last_id_hash(&self) -> u64 {
    if let Some(last) = self.ordered.back() {
      return event_id_hash(event_id(last));
    }
    let Some(prefix) = self.prefix.as_ref() else { return 0 };
    prefix
      .indexed_tail(1)
      .first()
      .and_then(|event| event.get("id").and_then(CompactValue::as_str))
      .map_or(0, event_id_hash)
  }

  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// The index a checkpoint's covered events make, unparsed until a reference-based read asks for them.
  pub(crate) fn from_prefix(index: Arc<PrefixIndex>) -> Self {
    Self {
      by_hash: imbl::HashMap::new(),
      ordered: Vector::new(),
      prefix: Some(index),
      materialized: OnceLock::new(),
    }
  }

  pub fn get(&self, id: &str) -> Option<&SharedChatEvent> {
    self.get_hashed(id, event_id_hash)
  }

  /// Return the first event for each selected id, ordered by its first occurrence in the history.
  pub fn events_in_history_order(&self, ids: &HashSet<String>) -> Vec<SharedChatEvent> {
    let mut found = Vec::with_capacity(ids.len());
    for id in ids {
      if let Some((offset, event)) =
        self.prefix.as_ref().and_then(|prefix| prefix.find_with_offset(id))
      {
        found.push((0usize, offset, event));
      } else if let Some((offset, event)) = self.tail_event(id) {
        found.push((1usize, offset, Arc::clone(event)));
      }
    }
    found.sort_by_key(|(segment, offset, _)| (*segment, *offset));
    found.into_iter().map(|(_, _, event)| event).collect()
  }

  pub(crate) fn get_hashed(
    &self,
    id: &str,
    hash_id: impl FnOnce(&str) -> u64,
  ) -> Option<&SharedChatEvent> {
    if let Some(bucket) = self.by_hash.get(&hash_id(id)) {
      let first = &self.ordered[bucket.first];
      if event_id(first) == id {
        return Some(first);
      }
      if let Some(collisions) = bucket.collisions.as_ref()
        && let Some(found) =
          collisions.iter().map(|index| &self.ordered[*index]).find(|event| event_id(event) == id)
      {
        return Some(found);
      }
    }
    self.prefix_events().iter().find(|event| event_id(event) == id)
  }

  /// The selected event in the appended in-memory suffix, with its position in that suffix.
  fn tail_event(&self, id: &str) -> Option<(usize, &SharedChatEvent)> {
    let bucket = self.by_hash.get(&event_id_hash(id))?;
    let matches = std::iter::once(bucket.first)
      .chain(bucket.collisions.as_deref().unwrap_or_default().iter().copied());
    matches.map(|offset| (offset, &self.ordered[offset])).find(|(_, event)| event_id(event) == id)
  }

  /// Whether an event with this id is in the index. The checkpoint's prefix and the suffix answer from their tables,
  /// so an absent id parses no prefix line.
  pub fn contains_key(&self, id: &str) -> bool {
    self.find_event(id).is_some()
  }

  /// The first event with this id in history order, found through the same tables as [`Self::contains_key`]. It
  /// parses only the one prefix line that matches, and never the whole prefix.
  pub fn find_event(&self, id: &str) -> Option<SharedChatEvent> {
    if let Some(found) = self.prefix.as_ref().and_then(|prefix| prefix.find(id)) {
      return Some(found);
    }
    self.tail_event(id).map(|(_, event)| Arc::clone(event))
  }

  /// The indexed events that can hold the string `text`, in history order: every event with it, and possibly others.
  /// A checkpoint's prefix parses only the lines that contain it. A text that JSON would write escaped takes every event.
  #[cfg(test)]
  pub(crate) fn events_naming(&self, text: &str) -> Vec<SharedChatEvent> {
    let written_raw =
      text.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\' | b'/'));
    match self.prefix.as_ref().filter(|_| written_raw && !text.is_empty()) {
      Some(prefix) => {
        prefix.events_containing(text).into_iter().chain(self.ordered.iter().cloned()).collect()
      }
      None => self.values().cloned().collect(),
    }
  }

  pub fn iter(&self) -> impl Iterator<Item = (&str, &SharedChatEvent)> {
    self.values().map(|event| (event_id(event), event))
  }

  pub fn values(&self) -> impl Iterator<Item = &SharedChatEvent> {
    self.prefix_events().iter().chain(self.ordered.iter())
  }

  /// Each indexed event in history order, exactly the sequence [`Self::values`] yields. A prefix that was never
  /// materialized is walked line by line — each line decoded, handed over and dropped — so the walk's memory stays
  /// bounded; a prefix already parsed is used as it is. The appended tail follows the prefix.
  pub(crate) fn for_each(&self, mut visit: impl FnMut(&ChatEvent)) {
    if let Some(prefix) = self.prefix.as_ref() {
      if self.materialized.get().is_some() {
        for event in self.prefix_events() {
          visit(event.as_ref());
        }
      } else {
        let mut seen = HashSet::new();
        prefix.for_each(|event| {
          let Some(id) = event.get("id").and_then(CompactValue::as_str) else { return };
          if seen.insert(id.to_string()) {
            visit(&event);
          }
        });
      }
    }
    for event in &self.ordered {
      visit(event.as_ref());
    }
  }

  /// The checkpoint's covered events in insertion order, parsed on the first reference-based read.
  fn prefix_events(&self) -> &[SharedChatEvent] {
    self.materialized.get_or_init(|| match self.prefix.as_ref() {
      Some(prefix) => Arc::new(IndexSeed::parse(prefix)),
      None => Arc::default(),
    })
  }

  pub(crate) fn insert(&mut self, event: SharedChatEvent) -> bool {
    self.insert_hashed(event, event_id_hash)
  }

  pub(crate) fn insert_hashed(
    &mut self,
    event: SharedChatEvent,
    hash_id: impl FnOnce(&str) -> u64,
  ) -> bool {
    let id = event_id(&event);
    // The checkpoint's covered events came first, so an id they hold is a repeat.
    if let Some(prefix) = self.prefix.as_ref()
      && prefix.find(id).is_some()
    {
      return false;
    }
    let hash = hash_id(id);
    let index = self.ordered.len();
    match self.by_hash.get_mut(&hash) {
      Some(bucket) => {
        if event_id(&self.ordered[bucket.first]) == id {
          return false;
        }
        if let Some(collisions) = bucket.collisions.as_ref()
          && collisions.iter().any(|index| event_id(&self.ordered[*index]) == id)
        {
          return false;
        }
        self.ordered.push_back(event);
        match &mut bucket.collisions {
          Some(collisions) => collisions.push(index),
          None => bucket.collisions = Some(vec![index]),
        }
      }
      None => {
        self.ordered.push_back(event);
        self.by_hash.insert(hash, EventIdBucket { first: index, collisions: None });
      }
    }
    true
  }
}

/// A prefix's events parsed into the index form, once: each kept line with a string id, first occurrence of an id only,
/// exactly as the whole-log fold inserts them.
struct IndexSeed;

impl IndexSeed {
  fn parse(prefix: &PrefixIndex) -> Vec<SharedChatEvent> {
    let lines = crate::ndjson::split_lines_of(
      &prefix.bytes[prefix.lines_start..prefix.lines_end],
      &prefix.decode,
    );
    let mut seen = HashSet::with_capacity(lines.len());
    let mut events = Vec::with_capacity(prefix.events);
    for event in lines {
      let Some(id) = event.get("id").and_then(CompactValue::as_str) else { continue };
      if seen.insert(id.to_string()) {
        events.push(Arc::new(event));
      }
    }
    events
  }
}

impl Index<&str> for EventIdIndex {
  type Output = ChatEvent;

  fn index(&self, id: &str) -> &Self::Output {
    self.get(id).expect("indexed event id is present").as_ref()
  }
}

fn event_id(event: &ChatEvent) -> &str {
  event
    .get("id")
    .and_then(CompactValue::as_str)
    .expect("event id index only stores events with string ids")
}

/// A stable 64-bit FNV-1a hash of an event id.
///
/// The checkpoint's sorted table stores these values, so the function must not change between builds. A table written
/// by one build is read by the next, and a hash that moved would make every lookup miss. That is why the index does
/// not use `DefaultHasher`, whose algorithm Rust does not promise to keep.
pub(crate) fn event_id_hash(id: &str) -> u64 {
  let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
  for byte in id.bytes() {
    hash ^= u64::from(byte);
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
  }
  hash
}

/// A node's task facts, folded from the history covered by the store memo.
#[derive(Clone, Debug)]
pub struct NodeFacts {
  pub(crate) task: Result<TaskFacts, String>,
}

impl NodeFacts {
  /// The task fold, or the error returned for the same history.
  pub fn task(&self) -> StoreResult<&TaskFacts> {
    self.task.as_ref().map_err(|message| StoreError::new(message.clone()))
  }
}

impl Default for NodeFacts {
  fn default() -> Self {
    Self { task: Ok(TaskFacts::default()) }
  }
}

/// The live history identity covered by a node-facts memo.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NodeFactsKey {
  Cached { generation: u64, covered: usize },
  File(FileIdentity),
}

/// A node's folded facts and the history they cover.
#[derive(Clone)]
pub(crate) struct CachedNodeFacts {
  pub(crate) key: NodeFactsKey,
  pub(crate) list_identity: Arc<()>,
  pub(crate) archived: usize,
  pub(crate) covered: usize,
  pub(crate) facts: Arc<NodeFacts>,
}

/// The answer of [`crate::Store::linked_pages`] with the history it was folded from: the live log at `identity`, whose
/// size is the offset of `log`.
pub(crate) struct LinkedPagesMemo {
  pub(crate) identity: FileIdentity,
  pub(crate) log: Arc<LogPrefix>,
  pub(crate) pages: Arc<BTreeSet<String>>,
}

/// The sessions whose artifact pages the page search lists, in memory and bounded by the session count. The one walk
/// of the sessions directory adds every session whose `artifacts` directory reads; an appended web reply or web
/// status that links the session's own page adds its session as the line lands, so a page delivered after the walk
/// is found by the next search without a restart.
#[derive(Default)]
pub(crate) struct ArtifactSessions {
  pub(crate) sessions: HashSet<Arc<str>>,
  /// The walk of the sessions directory ended. Until it does, [`Store::artifact_page_sessions`] answers only
  /// after it.
  pub(crate) walked: bool,
}

/// A node's [`NodeState`], the history it covers and its version. A new version marks every change of the state.
#[derive(Clone)]
pub(crate) struct CachedNodeState {
  pub(crate) key: NodeStateKey,
  pub(crate) archived: usize,
  pub(crate) version: u64,
}

/// The live history a [`CachedNodeState`] covers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NodeStateKey {
  /// The first `covered` events of the live cache at `generation`, keyed as [`CachedNodeFacts`] is. A read after
  /// appends extends the fold by the appended suffix.
  Cached { generation: u64, covered: usize },
  /// The log file with this identity, after an eviction dropped the cached list. The state is sealed: a read that finds
  /// another file, or a warm cache, folds the history again.
  File(FileIdentity),
}

/// A node's memoized [`TaskTreeActivity`]: the node's own run-record generation and the history identity it was derived
/// at. A write to another session leaves the entry in place. A verdict that read `/proc` is never stored.
#[derive(Clone)]
pub(crate) struct CachedActivity {
  pub(crate) session_records_generation: u64,
  pub(crate) identity: Option<FileIdentity>,
  pub(crate) activity: TaskTreeActivity,
}

/// A node's run facts folded from its history at one identity. The outcomes memo holds the same key.
#[derive(Clone)]
pub(crate) struct CachedRunFactsAt {
  pub(crate) identity: Option<FileIdentity>,
  pub(crate) facts: Arc<RunFacts>,
}

/// The node's current work verdict: `work_state` is the sidebar's running/waiting/idle spelling, while
/// `has_queued_start` marks a queued run that can still start, which keeps a line active as a running one does.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskTreeActivity {
  pub has_running_tasks: bool,
  pub work_state: String,
  /// Whether an unsettled queued run of the open task can still start or be reported: not foreign to this home,
  /// not under a closed ancestor, not withheld, and for a queued manager turn with no bound input, one that pending
  /// inputs still give a turn.
  pub has_queued_start: bool,
}

impl TaskTreeActivity {
  /// Whether the node's own work keeps a line active: a running task, or a queued run that can still start.
  pub fn is_active(&self) -> bool {
    self.has_running_tasks || self.has_queued_start
  }
}

/// One child row of a task-tree page: the node's derived facts, read in one pass over the history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskTreeRow {
  pub session_id: String,
  pub task_state: String,
  pub work_state: String,
  /// Whether the row's own activity is active for a wake check: `work_state` running or a queued run that can start.
  pub has_queued_start: bool,
  /// Whether any descendant's activity is active for a wake check, judged in the same pass as the row's counts.
  pub has_active_descendant: bool,
  pub archived: bool,
  pub child_count: usize,
  pub open_descendant_count: usize,
  pub running_descendant_count: usize,
}

/// One computed task-tree page kept for the repeat requests whose inputs still hold.
///
/// The rows change when the index build, a run record or any history the row pass read changes. The stored identities
/// name exactly the histories that pass read, so a repeat request re-reads those and serves the rows when every
/// identity still matches. Its history-change count tells the repeat request when no re-read is needed at all.
pub(crate) struct CachedTreePage {
  /// The index build whose metadata and structure the rows were rendered from. A later build may carry the same
  /// revision while a rename or an unread flip changed a row's fields, so the identity is the build, not the revision.
  pub(crate) build_id: u64,
  pub(crate) records_generation: u64,
  /// The store's live-history change count when the row pass started reading these histories.
  pub(crate) history_changes: u64,
  pub(crate) parent_id: Option<String>,
  pub(crate) include_archived: bool,
  pub(crate) after: Option<(UtcDateTime, String)>,
  pub(crate) limit: usize,
  /// The histories the row pass read, in read order: the session ids the test hook names, and their paths relative to
  /// the sessions directory.
  ///
  /// The paths are built with the page, so a hit stats them as they are instead of formatting one path per row.
  pub(crate) ids: Arc<Vec<String>>,
  pub(crate) paths: Arc<Vec<CString>>,
  pub(crate) identity_values: Vec<Option<FileIdentity>>,
  /// The rendered rows, shared so a hit hands the same page out without cloning a row's strings.
  pub(crate) rows: Arc<Vec<TaskTreeRow>>,
  pub(crate) has_more: bool,
}

#[derive(Clone)]
pub(crate) struct TreeIndex {
  pub(crate) metas: HashMap<String, Arc<SessionMetadata>>,
  pub(crate) children: HashMap<Option<String>, Vec<String>>,
  pub(crate) revision: String,
  pub(crate) derived_archived_ids: Arc<Vec<String>>,
  pub(crate) archive_by_id: HashMap<String, bool>,
  /// Identifies this build, so a reader can tell one index apart from a later build that carries the same revision.
  pub(crate) build_id: u64,
  /// Every input this build read, sorted by session id: the session directories, their metadata files and their
  /// live histories. A refresh that reads the same inputs serves this index instead of building it again.
  pub(crate) inputs: Vec<TreeIndexInput>,
  /// Each indexed session's structural line, keyed by session id. The revision is the SHA-256 of these lines in sorted
  /// order, so an incremental patch recomputes it from the lines it changed.
  pub(crate) structural_lines: HashMap<String, String>,
}

/// What one session contributes to the tree index: the two files the index's metadata and task state come from.
///
/// The metadata file carries the parent, the profile, the status and the archive offset. The live history's identity
/// carries the newest lifecycle fact, and the archive segments the state walk reads behind it. The archive segments
/// move only in the write that replaces the live log and raises the archive offset, so both of them are read here. Equal
/// inputs on every session mean an equal index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TreeIndexInput {
  pub(crate) session_id: String,
  pub(crate) metadata: Option<(u64, i64, i64)>,
  pub(crate) history: Option<FileIdentity>,
}

/// The most ancestors one chain walk follows before it reports the chain as overlong.
pub(crate) const TASK_ANCESTOR_HOP_LIMIT: usize = 1000;

/// The metadata of one indexed node. A node the index lacks answers its 404.
pub(crate) fn index_meta<'a>(
  index: &'a TreeIndex,
  session_id: &str,
) -> StoreResult<&'a SessionMetadata> {
  index.metas.get(session_id).map(Arc::as_ref).ok_or_else(|| StoreError::task_not_found(session_id))
}

/// One session's structural line: the fields the revision hashes, in the form every index build writes.
///
pub(crate) fn structural_line(meta: &SessionMetadata, task_state: &str, archived: bool) -> String {
  let profile = serde_json::to_value(meta.profile).expect("task profile serializes to JSON");
  format!(
    "{}|{}|{}|{}|{}|{}",
    meta.id,
    meta.task_parent_id.as_deref().unwrap_or_default(),
    profile.as_str().expect("task profile serializes as a string"),
    meta.status.as_str(),
    task_state,
    if archived { "True" } else { "False" },
  )
}

/// Whether a [`structural_line`] records its own task state as open: the field before the archive
/// flag.
pub(crate) fn structural_line_is_open(line: &str) -> bool {
  line.rsplit('|').nth(1) == Some("open")
}

/// The revision of an index: the SHA-256 of its structural lines in sorted order.
pub(crate) fn revision_of(lines: &HashMap<String, String>) -> String {
  let mut sorted: Vec<&str> = lines.values().map(String::as_str).collect();
  sorted.sort_unstable();
  sha256_hex(&sorted.join("\n"))
}

/// The ancestors of a node, nearest first.
pub(crate) fn ancestor_ids(index: &TreeIndex, session_id: &str) -> StoreResult<Vec<String>> {
  let mut chain = Vec::new();
  let mut seen = HashSet::from([session_id.to_string()]);
  let mut current =
    index.metas.get(session_id).ok_or_else(|| StoreError::task_not_found(session_id))?;
  while let Some(parent_id) = current.task_parent_id.as_deref() {
    if !seen.insert(parent_id.to_string()) {
      return Err(StoreError::conflict(vec![format!("task relation cycle through {parent_id}")]));
    }
    current = index.metas.get(parent_id).ok_or_else(|| StoreError::task_not_found(parent_id))?;
    chain.push(parent_id.to_string());
    if chain.len() > TASK_ANCESTOR_HOP_LIMIT {
      return Err(StoreError::conflict(vec![format!(
        "ancestor chain of {session_id} exceeds {TASK_ANCESTOR_HOP_LIMIT} hops"
      )]));
    }
  }
  Ok(chain)
}

/// Whether the task sits strictly below the caller's task: the agent subtree test that reparent and archive share.
pub(crate) fn task_below_caller(
  index: &TreeIndex,
  caller_task: &str,
  session_id: &str,
) -> StoreResult<bool> {
  Ok(ancestor_ids(index, session_id)?.iter().any(|id| id == caller_task))
}

/// Whether the node is the caller's task or sits below it: the subtree test that reparent scope and cron binding share.
pub(crate) fn within_caller_subtree(
  index: &TreeIndex,
  caller_task: &str,
  session_id: &str,
) -> StoreResult<bool> {
  Ok(
    session_id == caller_task
      || ancestor_ids(index, session_id)?.iter().any(|id| id == caller_task),
  )
}

/// The index cache's mutex payload: the published snapshot and the sessions whose cached entries are stale.
///
/// `dirty` holds sessions a single-session mutation touched since the snapshot's last patch. A reader merges them in
/// before it returns the snapshot. Cold builds leave these marks in place and merge them after publishing.
///
/// `merging` holds the marks a merge has taken from `dirty` and not yet applied. The merge clears it in the same lock
/// that applies them, so a mark is pending in one of the two sets until the snapshot holds its session.
#[derive(Default)]
pub(crate) struct TreeIndexSlot {
  pub(crate) cached: Option<CachedTreeIndex>,
  pub(crate) dirty_tree_sessions: HashSet<String>,
  pub(crate) merging_tree_sessions: HashSet<String>,
  /// What last invalidated the snapshot, for the next full build's log line. None with no invalidation since the last
  /// published build.
  pub(crate) rebuild_cause: Option<&'static str>,
}

impl TreeIndexSlot {
  /// Whether a mark is pending: not yet taken by a merge, or taken and not yet applied.
  pub(crate) fn has_pending_marks(&self) -> bool {
    !self.dirty_tree_sessions.is_empty() || !self.merging_tree_sessions.is_empty()
  }
}

pub(crate) struct CachedTreeIndex {
  pub(crate) generation: u64,
  pub(crate) built_at: Instant,
  pub(crate) index: Arc<TreeIndex>,
  /// The sessions directory's identity the renewal's name check last proved. The build reads it before the directory's
  /// names. A renewal that finds the names and inputs hold moves it to the identity it read. A matching identity means
  /// the names cannot have moved, so the renewal compares the sessions' inputs alone.
  pub(crate) sessions_dir: Option<FileIdentity>,
  /// The first input the next renewal compares: each renewal reads the next slice of the build's inputs, and the
  /// cursor wraps once a sweep has compared every session's inputs.
  pub(crate) sweep_cursor: usize,
}

/// A node's last task-state verdict, keyed by the live log's identity. `archive_digest` is the archive set's digest read
/// with the verdict; `None` when none was read, so the next change walks the history in full.
#[derive(Clone)]
pub(crate) struct CachedTaskStateTail {
  pub(crate) identity: Option<FileIdentity>,
  pub(crate) archive_digest: Option<String>,
  pub(crate) state: String,
}

/// Which side of the history identity's stat a test hook observes.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IdentityStage {
  BeforeStat,
  AfterStat,
}

/// A test hook that observes each history identity read of a session.
#[cfg(test)]
pub(crate) type IdentityHook = Arc<dyn Fn(&str, IdentityStage) + Send + Sync>;

/// The newest `prompt_changed` fact of each scope in a live log.
#[derive(Clone, Default)]
pub(crate) struct LivePromptChanges {
  pub(crate) subtree: Option<SharedChatEvent>,
  pub(crate) node: Option<SharedChatEvent>,
}

/// A sealed boot scan's prompt facts and the log identity they cover.
pub(crate) struct SealedPromptChanges {
  pub(crate) identity: FileIdentity,
  pub(crate) changes: LivePromptChanges,
}
