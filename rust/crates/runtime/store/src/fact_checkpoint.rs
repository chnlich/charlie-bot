//! The persistent fact checkpoint of one session's history.
//!
//! A recovery or first-status-read scan folds a session's archived events and then its live log into the node and run
//! facts. The checkpoint holds that fold. The fold holds the task facts, the run facts and the newest prompt fact of
//! each scope. Beside them sit the archive files, the byte offset of the live log they cover, and two digests of the
//! covered prefix. A later cold read reads those facts and folds only the bytes appended past the offset. Its cost then
//! follows the folded state it proves and the appended tail, not the history the state covers.
//!
//! The folded facts do not carry the event index, which is one entry per event and most of the covered history. The
//! checkpoint keeps the events themselves as the scan kept them, one compact line per kept event in log order. Beside
//! them sits a sorted `(id hash, line offset)` table over the lines that carry an id. The event index is built from
//! those two sections only when a reader asks for an event by reference. A membership test costs one binary search and
//! one line's parse. A fold of the appended tail compares each of its ids against the table without parsing the rest.
//!
//! The file is never synced. Its name carries the format version ([`crate::layout::fact_checkpoint_file_name`]), so a
//! release reads only the file its own version wrote. Every read validates it against its sources before use. The
//! sources are the archived extent, each archive file's name, size and modification time, and the live log's length
//! (which must cover the offset). They also include the line boundary at the offset and the SHA-256 of the last
//! [`crate::log_prefix::WINDOW_BYTES`] of the covered prefix. A checkpoint that is absent, truncated, torn, stale or
//! written against another log fails that check, and the cold read scans the log whole. That full scan is also the
//! recovery a missing checkpoint gives.

use std::collections::HashSet;
use std::io::{self, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use charliebot_core::fsutil;
use charliebot_core::fsutil::FileBytes;
use charliebot_core::text_repr::{self, JsonStyle};
use imbl::{HashMap, Vector};
use serde_json::{Map, Value, json};

use crate::StoreResult;
use crate::compact::CompactValue;
use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::layout::FACT_CHECKPOINT_VERSION;
use crate::log_prefix::{ArchiveMark, LogPrefix, window_sha};
use crate::metadata::TASK_STATE;
use crate::run_facts::RunFacts;
use crate::task_tree_state::{
  EventIdIndex, LineDecoder, LivePromptChanges, NodeFacts, PrefixIndex, TaskFacts, event_id_hash,
};
use crate::waiting_clicks::{MAX_CLICKED_WAITING_ITEMS, clicked_from_value, clicked_value};

/// One event-id table entry: a little-endian `u64` id hash and a `u32` offset of the event's line in the index section.
pub(crate) const TABLE_ENTRY_BYTES: usize = 12;
/// The checkpoint's JSON style: one object per line, no spaces between members.
const CHECKPOINT_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ",",
  key_separator: ":",
  indent: None,
};

/// The facts a scan folded from the prefix of one history, and the prefix they cover.
pub(crate) struct FactCheckpoint {
  /// The history the facts were folded from. Its `archived` count is also the archived events among the kept lines: the
  /// scan keeps exactly the session's `archive_offset` events from its archive files, so the live events' fold begins
  /// there.
  pub(crate) log: LogPrefix,
  /// The live events among the kept lines.
  pub(crate) covered: usize,
  head_sha: String,
  /// The bytes of the index section, which the file holds last.
  index_bytes: u64,
  /// The unique event ids the table indexes, and so the table's entry count.
  index_events: usize,
  /// The table's byte count, `index_events * TABLE_ENTRY_BYTES`.
  table_bytes: u64,
}

/// The facts a checkpoint file holds, with its event index left unparsed behind the facts.
pub(crate) struct ParsedCheckpoint {
  pub(crate) checkpoint: FactCheckpoint,
  pub(crate) facts: NodeFacts,
  pub(crate) runs: RunFacts,
  pub(crate) prompt_changes: LivePromptChanges,
  /// The file's event lines and table, the same view the facts' index reads through.
  pub(crate) prefix: Arc<PrefixIndex>,
}

impl FactCheckpoint {
  /// Whether this checkpoint's facts cover a prefix of `live`: the file still holds its offset bytes, its history holds
  /// ([`LogPrefix::holds`]) and its `head_sha` matches.
  pub(crate) fn covers(&self, live: &[u8], archives: usize, archive_marks: &[ArchiveMark]) -> bool {
    let offset = self.log.offset as usize;
    let start = LogPrefix::window_start(self.log.offset) as usize;
    live.len() >= offset
      && self.log.holds(&live[start..offset], archives, archive_marks)
      && self.head_sha == window_sha(live, 0)
  }

  /// The fields of a checkpoint's header line, or `None` when the line is not a header of this version.
  pub(crate) fn from_header(header: &[u8]) -> Option<Self> {
    let value: Value = serde_json::from_slice(header).ok()?;
    let object = value.as_object()?;
    if object.get("version")?.as_u64()? != FACT_CHECKPOINT_VERSION {
      return None;
    }
    let archive_marks = object
      .get("archives")?
      .as_array()?
      .iter()
      .map(|mark| {
        let mark = mark.as_object()?;
        Some(ArchiveMark {
          name: mark.get("name")?.as_str()?.to_string(),
          size: mark.get("size")?.as_u64()?,
          mtime_ns: i128::from(mark.get("mtime_ns")?.as_i64()?),
        })
      })
      .collect::<Option<Vec<_>>>()?;
    let checkpoint = Self {
      log: LogPrefix {
        archived: usize::try_from(object.get("archived")?.as_u64()?).ok()?,
        archive_marks,
        offset: object.get("offset")?.as_u64()?,
        tail_sha: object.get("tail_sha")?.as_str()?.to_string(),
      },
      covered: usize::try_from(object.get("covered")?.as_u64()?).ok()?,
      head_sha: object.get("head_sha")?.as_str()?.to_string(),
      index_bytes: object.get("index_bytes")?.as_u64()?,
      index_events: usize::try_from(object.get("index_events")?.as_u64()?).ok()?,
      table_bytes: object.get("table_bytes")?.as_u64()?,
    };
    if checkpoint.table_bytes != (checkpoint.index_events as u64) * (TABLE_ENTRY_BYTES as u64) {
      return None;
    }
    Some(checkpoint)
  }

  /// The header of a checkpoint file's bytes, with the byte ranges of its facts line and of its event lines, none of
  /// them parsed. It is `None` when the bytes are not a checkpoint of this version or do not hold the sections their
  /// header names.
  pub(crate) fn sections(bytes: &[u8]) -> Option<(Self, Range<usize>, Range<usize>)> {
    let header_end = memchr::memchr(b'\n', bytes)?;
    let checkpoint = Self::from_header(&bytes[..header_end])?;
    let facts_start = header_end + 1;
    let facts_end = facts_start + memchr::memchr(b'\n', &bytes[facts_start..])?;
    let table_start = facts_end + 1;
    let lines_start = table_start.checked_add(usize::try_from(checkpoint.table_bytes).ok()?)?;
    let lines_end = lines_start.checked_add(usize::try_from(checkpoint.index_bytes).ok()?)?;
    // A file shorter than its header names was torn by a writer that stopped. A longer one was extended by hand.
    if lines_end != bytes.len() || (lines_end > lines_start && bytes[lines_end - 1] != b'\n') {
      return None;
    }
    Some((checkpoint, facts_start..facts_end, lines_start..lines_end))
  }

  /// The checkpoint a file's bytes hold, with the byte offset where its facts line begins. It is `None` when the bytes
  /// are not a checkpoint of this version or do not hold the sections their header names.
  pub(crate) fn parse(bytes: &Arc<FileBytes>, decode: LineDecoder) -> Option<ParsedCheckpoint> {
    let (checkpoint, facts_range, lines) = Self::sections(bytes)?;
    let table_start = facts_range.end + 1;
    let (lines_start, lines_end) = (lines.start, lines.end);
    let facts: Value = serde_json::from_slice(&bytes[facts_range]).ok()?;
    let TaskCheckpointFacts { mut facts, runs, prompt_changes } = task_facts_from_value(&facts)?;
    let prefix = Arc::new(PrefixIndex {
      bytes: Arc::clone(bytes),
      lines_start,
      lines_end,
      table_start,
      events: checkpoint.index_events,
      decode,
    });
    facts.events_by_id = EventIdIndex::from_prefix(Arc::clone(&prefix));
    Some(ParsedCheckpoint {
      checkpoint,
      facts: NodeFacts { task: Ok(facts) },
      runs,
      prompt_changes,
      prefix,
    })
  }
}

/// The facts line of a checkpoint.
struct TaskCheckpointFacts {
  facts: TaskFacts,
  runs: RunFacts,
  prompt_changes: LivePromptChanges,
}

/// The checkpoint file a scan of `file` leaves: the facts it folded and the events it kept, which the file holds as
/// the event index. A fold whose task facts fail builds no file, so [`CheckpointFile::new`] returns the error.
pub(crate) struct CheckpointFile {
  pub(crate) header: String,
  pub(crate) facts: String,
  pub(crate) table: Vec<(u64, u32)>,
  pub(crate) lines: Vec<u8>,
}

/// One scan's fold and the events it kept: what a checkpoint file writes.
pub(crate) struct CheckpointFold<'a> {
  pub(crate) archived: usize,
  pub(crate) covered: usize,
  pub(crate) archive_marks: &'a [ArchiveMark],
  pub(crate) file: &'a [u8],
  pub(crate) facts: &'a NodeFacts,
  pub(crate) runs: &'a RunFacts,
  pub(crate) prompt_changes: &'a LivePromptChanges,
  pub(crate) kept: &'a [&'a SharedChatEvent],
}

impl CheckpointFile {
  /// The checkpoint over `fold`. A fold whose task facts failed has none to store, so its error is returned and the
  /// caller reports it.
  pub(crate) fn new(fold: CheckpointFold<'_>) -> StoreResult<Self> {
    let CheckpointFold {
      archived,
      covered,
      archive_marks,
      file,
      facts,
      runs,
      prompt_changes,
      kept,
    } = fold;
    let task = facts.task()?;
    let (lines, table) = encode_index(kept);
    Ok(Self {
      header: header_text(archived, covered, file, archive_marks, lines.len(), table.len()),
      facts: facts_to_value(task, runs, prompt_changes),
      table,
      lines: lines.into_bytes(),
    })
  }

  /// Write the file to `path`. A torn or stale copy fails validation and the next cold read scans the log whole, so the
  /// write takes no sync. A cold read can run under the control lock, so the swap is an exchange.
  pub(crate) fn write(&self, path: &Path) -> StoreResult<()> {
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent).map_err(|error| crate::path_error(parent, error))?;
    }
    fsutil::atomic_write_stream_exchanged(path, |stream| {
      stream.write_all(self.header.as_bytes())?;
      stream.write_all(b"\n")?;
      stream.write_all(self.facts.as_bytes())?;
      stream.write_all(b"\n")?;
      for (hash, offset) in &self.table {
        stream.write_all(&hash.to_le_bytes())?;
        stream.write_all(&offset.to_le_bytes())?;
      }
      stream.write_all(&self.lines)
    })
    .map_err(|error: io::Error| crate::path_error(path, error))
  }
}

/// The header line of a checkpoint over `file`: the fold's counts, the archive files it folded, the byte lengths of the
/// index section and its table, and the digests of the covered prefix's two ends.
pub(crate) fn header_text(
  archived: usize,
  covered: usize,
  file: &[u8],
  archive_marks: &[ArchiveMark],
  index_bytes: usize,
  index_events: usize,
) -> String {
  let mut header = Map::new();
  header.insert("version".to_string(), json!(FACT_CHECKPOINT_VERSION));
  header.insert("archived".to_string(), json!(archived));
  header.insert("covered".to_string(), json!(covered));
  header.insert("offset".to_string(), json!(file.len() as u64));
  header.insert("head_sha".to_string(), Value::String(window_sha(file, 0)));
  header.insert("tail_sha".to_string(), Value::String(window_sha(file, file.len())));
  header.insert(
    "archives".to_string(),
    Value::Array(
      archive_marks
        .iter()
        .map(|mark| {
          json!({"name": mark.name, "size": mark.size, "mtime_ns": i64::try_from(mark.mtime_ns).unwrap_or_default()})
        })
        .collect(),
    ),
  );
  header.insert("index_bytes".to_string(), json!(index_bytes as u64));
  header.insert("index_events".to_string(), json!(index_events));
  header.insert("table_bytes".to_string(), json!(index_events * TABLE_ENTRY_BYTES));
  text_repr::json_dumps(&Value::Object(header), &CHECKPOINT_JSON)
}

/// The kept events' lines and the table that points into them. A table entry is the event id's stable hash and the
/// line's offset in the index section, taken at the event's first occurrence. The fold inserts an id once.
fn encode_index(kept: &[&SharedChatEvent]) -> (String, Vec<(u64, u32)>) {
  let mut lines = String::new();
  let mut table: Vec<(u64, u32)> = Vec::new();
  let mut ids: HashSet<String> = HashSet::new();
  for event in kept {
    let offset =
      u32::try_from(lines.len()).expect("one session's index section fits in four gigabytes");
    if let Some(id) = event.get("id").and_then(CompactValue::as_str)
      && ids.insert(id.to_string())
    {
      table.push((event_id_hash(id), offset));
    }
    encode_event(event, &mut lines);
    lines.push('\n');
  }
  table.sort_unstable();
  (lines, table)
}

/// The first byte of a stand-in line: [`STAND_IN_TAG`] when it carries the event id, [`TYPE_ONLY_TAG`] when not.
pub(crate) const STAND_IN_TAG: u8 = b'S';
/// The first byte of a stand-in line whose event has no string id.
pub(crate) const TYPE_ONLY_TAG: u8 = b'T';

/// The event's JSON for the checkpoint, without its `event_index` stamp. The stamp marks the event's place in the
/// log's index space at read time; the checkpoint's own line order rebuilds that place, so persisting the stamp
/// would only add a stale copy the next read could mistake for a fresh one.
fn checkpoint_event_value(event: &SharedChatEvent) -> Value {
  let mut value = event.to_value();
  if let Value::Object(fields) = &mut value {
    fields.remove(charliebot_core::event_types::EVENT_INDEX);
  }
  value
}

/// Append one kept event's line, without its newline.
pub(crate) fn encode_event(event: &SharedChatEvent, line: &mut String) {
  let mut stand_in = String::new();
  if !encode_stand_in(event, &mut stand_in) {
    stand_in.push_str(&text_repr::json_dumps(&checkpoint_event_value(event), &CHECKPOINT_JSON));
  }
  line.push_str(&stand_in);
}

/// The event lines the checkpoint file holds, in fold order. A chat-content stand-in is one [`STAND_IN_TAG`] line,
/// which the resume builds without a JSON parse. Any other event keeps its compact JSON line.
#[cfg(test)]
pub(crate) fn encode_events<'a>(events: impl IntoIterator<Item = &'a SharedChatEvent>) -> String {
  let mut text = String::new();
  for event in events {
    encode_event(event, &mut text);
    text.push('\n');
  }
  text
}

/// Write the stand-in line for an event that is one. The line is an object holding exactly its string `id` and `type`,
/// in that order, whose text holds no separator or line break. Returns whether the event was written.
fn encode_stand_in(event: &SharedChatEvent, line: &mut String) -> bool {
  let CompactValue::Object(entries) = event.as_ref() else {
    return false;
  };
  let (id, event_type) = match entries.as_ref() {
    [id, event_type] if id.key.as_str() == "id" && event_type.key.as_str() == "type" => {
      let (Some(id), Some(event_type)) = (id.value.as_str(), event_type.value.as_str()) else {
        return false;
      };
      (Some(id), event_type)
    }
    [event_type] if event_type.key.as_str() == "type" => {
      let Some(event_type) = event_type.value.as_str() else {
        return false;
      };
      (None, event_type)
    }
    _ => return false,
  };
  let plain = |text: &str| !text.bytes().any(|byte| matches!(byte, b'\t' | b'\n' | b'\r'));
  if !plain(event_type) || id.is_some_and(|id| !plain(id)) {
    return false;
  }
  match id {
    Some(id) => {
      line.push(STAND_IN_TAG as char);
      line.push_str(id);
      line.push('\t');
    }
    None => line.push(TYPE_ONLY_TAG as char),
  }
  line.push_str(event_type);
  true
}

/// The checkpoint's facts line: the folded task and run facts and the newest prompt fact of each scope.
pub(crate) fn facts_to_value(
  facts: &TaskFacts,
  runs: &RunFacts,
  prompt_changes: &LivePromptChanges,
) -> String {
  let mut object = Map::new();
  object.insert("facts".to_string(), task_facts_value(facts));
  object.insert("runs".to_string(), run_facts_value(runs));
  object.insert(
    "prompt_subtree".to_string(),
    prompt_changes.subtree.as_ref().map_or(Value::Null, checkpoint_event_value),
  );
  object.insert(
    "prompt_node".to_string(),
    prompt_changes.node.as_ref().map_or(Value::Null, checkpoint_event_value),
  );
  text_repr::json_dumps(&Value::Object(object), &CHECKPOINT_JSON)
}

fn sorted<'a>(set: impl IntoIterator<Item = &'a String>) -> Value {
  let mut values: Vec<&String> = set.into_iter().collect();
  values.sort();
  Value::Array(values.into_iter().map(|value| Value::String(value.clone())).collect())
}

/// The folded task facts as one object, without the event index, which the checkpoint's lines hold.
fn task_facts_value(facts: &TaskFacts) -> Value {
  let mut run_outcomes = Map::new();
  for (run_id, outcome) in &facts.run_outcomes {
    run_outcomes.insert(run_id.clone(), Value::String(outcome.clone()));
  }
  let mut run_finish_positions = Map::new();
  for (run_id, position) in &facts.run_finish_positions {
    run_finish_positions.insert(run_id.clone(), json!(position));
  }
  let mut first_close_by_request = Map::new();
  for (request_id, event) in &facts.first_close_by_request {
    first_close_by_request.insert(request_id.clone(), checkpoint_event_value(event));
  }
  let mut delivered_reports: Vec<Vec<String>> = facts
    .delivered_reports
    .iter()
    .map(|(child, event)| vec![child.clone(), event.clone()])
    .collect();
  delivered_reports.sort();
  let clicked = clicked_value(&facts.clicked);
  json!({
    TASK_STATE: facts.task_state,
    "run_outcomes": run_outcomes,
    "run_outcome_string_none_ids": sorted(&facts.run_outcome_string_none_ids),
    "run_finish_positions": run_finish_positions,
    "confirmed_input_ids": sorted(&facts.confirmed_input_ids),
    "input_candidates": events_value(&facts.input_candidates),
    "candidate_ids": sorted(&facts.candidate_ids),
    "imported_pending_ids": sorted(&facts.imported_pending_ids),
    "boundary_index": facts.boundary_index.map_or(Value::Null, |index| json!(index)),
    "boundary_open": facts.boundary_open,
    "close_events": events_value(&facts.close_events),
    "close_requests": events_value(&facts.close_requests),
    "page_handed_over": facts.page_handed_over,
    "user_spoke_after_page": facts.user_spoke_after_page,
    "close_request_ids": sorted(&facts.close_request_ids),
    "first_close_by_request": first_close_by_request,
    "delivered_reports": delivered_reports,
    "linked_pages": facts.linked_pages,
    "clicked": clicked,
    "model_switches": events_value(&facts.model_switches),
    "covered": facts.covered,
  })
}

/// The facts line as its facts, run facts and prompt changes, with an empty event index the checkpoint's sections fill.
fn task_facts_from_value(value: &Value) -> Option<TaskCheckpointFacts> {
  let object = value.as_object()?;
  let facts = object.get("facts")?;
  let field = |name: &str| facts.get(name);
  let run_outcomes = field("run_outcomes")?
    .as_object()?
    .iter()
    .map(|(run_id, outcome)| outcome.as_str().map(|outcome| (run_id.clone(), outcome.to_string())))
    .collect::<Option<HashMap<_, _>>>()?;
  let run_finish_positions = field("run_finish_positions")?
    .as_object()?
    .iter()
    .map(|(run_id, position)| usize_of(position).map(|position| (run_id.clone(), position)))
    .collect::<Option<HashMap<_, _>>>()?;
  let first_close_by_request = field("first_close_by_request")?
    .as_object()?
    .iter()
    .map(|(request_id, event)| {
      event.as_object().map(|_| (request_id.clone(), Arc::new(ChatEvent::from_value(event))))
    })
    .collect::<Option<HashMap<_, _>>>()?;
  let delivered_reports = field("delivered_reports")?
    .as_array()?
    .iter()
    .map(|pair| match pair.as_array()?.as_slice() {
      [child, event] => Some((child.as_str()?.to_string(), event.as_str()?.to_string())),
      _ => None,
    })
    .collect::<Option<imbl::HashSet<_>>>()?;
  let clicked = clicked_from_value(field("clicked")?)?;
  if clicked.len() > MAX_CLICKED_WAITING_ITEMS {
    return None;
  }
  let input_candidates: Vector<SharedChatEvent> =
    events_from_value(field("input_candidates")?)?.into();
  // A checkpoint written before `candidate_ids` existed rebuilds it from the candidate events.
  let candidate_ids = match field("candidate_ids") {
    Some(value) => strings_of(value)?.into_iter().collect(),
    None => input_candidates
      .iter()
      .filter_map(|event| event.get("id").and_then(CompactValue::as_str).map(str::to_string))
      .collect(),
  };
  let facts = TaskFacts {
    task_state: field(TASK_STATE)?.as_str()?.to_string(),
    run_outcomes,
    run_outcome_string_none_ids: strings_of(field("run_outcome_string_none_ids")?)?
      .into_iter()
      .collect(),
    run_finish_positions,
    confirmed_input_ids: strings_of(field("confirmed_input_ids")?)?.into_iter().collect(),
    input_candidates,
    candidate_ids,
    imported_pending_ids: strings_of(field("imported_pending_ids")?)?.into_iter().collect(),
    boundary_index: match field("boundary_index")? {
      Value::Null => None,
      value => Some(usize_of(value)?),
    },
    boundary_open: field("boundary_open")?.as_bool()?,
    close_events: events_from_value(field("close_events")?)?,
    close_requests: events_from_value(field("close_requests")?)?,
    page_handed_over: field("page_handed_over")?.as_bool()?,
    user_spoke_after_page: field("user_spoke_after_page")?.as_bool()?,
    close_request_ids: strings_of(field("close_request_ids")?)?.into_iter().collect(),
    first_close_by_request,
    delivered_reports,
    linked_pages: strings_of(field("linked_pages")?)?.into_iter().collect(),
    clicked,
    model_switches: events_from_value(field("model_switches")?)?,
    events_by_id: EventIdIndex::default(),
    covered: usize_of(field("covered")?)?,
  };
  Some(TaskCheckpointFacts {
    facts,
    runs: run_facts_from_value(object.get("runs")?)?,
    prompt_changes: LivePromptChanges {
      subtree: event_from_value(object.get("prompt_subtree")?)?,
      node: event_from_value(object.get("prompt_node")?)?,
    },
  })
}

fn events_value<'a>(events: impl IntoIterator<Item = &'a SharedChatEvent>) -> Value {
  Value::Array(events.into_iter().map(checkpoint_event_value).collect())
}

fn events_from_value(value: &Value) -> Option<Vec<SharedChatEvent>> {
  value
    .as_array()?
    .iter()
    .map(|item| item.as_object().map(|_| Arc::new(ChatEvent::from_value(item))))
    .collect()
}

fn event_from_value(value: &Value) -> Option<Option<SharedChatEvent>> {
  match value {
    Value::Null => Some(None),
    Value::Object(_) => Some(Some(Arc::new(ChatEvent::from_value(value)))),
    _ => None,
  }
}

fn usize_of(value: &Value) -> Option<usize> {
  usize::try_from(value.as_u64()?).ok()
}

fn strings_of(value: &Value) -> Option<Vec<String>> {
  value.as_array()?.iter().map(|item| item.as_str().map(str::to_string)).collect()
}

fn run_facts_value(facts: &RunFacts) -> Value {
  let mut outcomes = Map::new();
  for (run_id, outcome) in &facts.outcomes {
    outcomes.insert(
      run_id.clone(),
      outcome.as_ref().map_or(Value::Null, |outcome| Value::String(outcome.clone())),
    );
  }
  let mut stop_requests = Map::new();
  for (run_id, request_ids) in &facts.stop_requests {
    let mut ids: Vec<Option<String>> = request_ids.iter().cloned().collect();
    ids.sort();
    stop_requests.insert(
      run_id.clone(),
      Value::Array(ids.into_iter().map(|id| id.map_or(Value::Null, Value::String)).collect()),
    );
  }
  let mut withheld: Vec<&String> = facts.withheld.keys().collect();
  withheld.sort();
  // Older readers use the sorted ids. A checkpoint with ids alone cannot recover their reasons.
  json!({
    "outcomes": outcomes,
    "stop_requests": stop_requests,
    "withheld": withheld,
    "withheld_reasons": facts.withheld,
  })
}

fn run_facts_from_value(value: &Value) -> Option<RunFacts> {
  let object = value.as_object()?;
  let outcomes = object
    .get("outcomes")?
    .as_object()?
    .iter()
    .map(|(run_id, outcome)| {
      let outcome = match outcome {
        Value::Null => None,
        Value::String(outcome) => Some(outcome.clone()),
        _ => return None,
      };
      Some((run_id.clone(), outcome))
    })
    .collect::<Option<HashMap<_, _>>>()?;
  let stop_requests = object
    .get("stop_requests")?
    .as_object()?
    .iter()
    .map(|(run_id, ids)| {
      let ids = ids
        .as_array()?
        .iter()
        .map(|id| match id {
          Value::Null => Some(None),
          Value::String(id) => Some(Some(id.clone())),
          _ => None,
        })
        .collect::<Option<HashSet<_>>>()?;
      Some((run_id.clone(), ids))
    })
    .collect::<Option<HashMap<_, _>>>()?;
  let withheld = match object.get("withheld_reasons") {
    Some(value) => serde_json::from_value(value.clone()).ok()?,
    None if object.get("withheld")?.as_array()?.is_empty() => HashMap::new(),
    None => return None,
  };
  Some(RunFacts {
    outcomes,
    stop_requests,
    withheld,
    #[cfg(test)]
    observed_events: 0,
  })
}
