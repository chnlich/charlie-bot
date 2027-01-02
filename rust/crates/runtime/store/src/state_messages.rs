//! The message rows a session's files state: one row per input, request and lifecycle fact of the chat
//! log, derived by the one function the import, the start comparison and `state check` share.
//! `state` and `run_id` follow the claim rule the dispatcher applies, which `run_holds_inputs`
//! shares with `all_pending_inputs`, so a row is waiting and unheld exactly when the pending-input read
//! returns it.
//!
//! A row's insert fixes every column but `state`, `run_id` and `delivered_run`, which the facts alone
//! can still move. [`changed_message_rows`] names the rows one change altered from the events the
//! stored `msg_sig` position does not cover, so a live write pays for the change, not the history.

use std::collections::{BTreeMap, HashMap, HashSet};

use charliebot_core::event_types;
use charliebot_core::text_repr::{JINJA_TOJSON, json_dumps, sha256_hex};
use charliebot_state_db::{FileMark, MessageRow, RunRow, SessionRow, Tx};
use serde_json::{Map, Value, json};

use crate::StoreResult;
use crate::compact::CompactValue;
use crate::control_events::REQUEST_EVENT_CORE_FIELDS;
use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::fact_scan::is_chat_content;
use crate::metadata::UtcDateTime;
use crate::run_facts::{RunFacts, launch_withheld_stop_request_id};
use crate::run_record::RunRecord;
use crate::run_records::RunOutcomeKind;
use crate::task_tree::{admits_input, imported_pending_input_ids};
use crate::task_tree_state::{TaskFacts, event_id_hash};

/// What one thread's live passes handled, so a test can show that it does not grow with old messages.
#[cfg(test)]
pub(crate) mod work {
  use std::cell::Cell;

  #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
  pub(crate) struct Work {
    pub rows_read: usize,
    pub rows_built: usize,
    pub rows_written: usize,
    pub lines_decoded: usize,
  }

  thread_local!(static WORK: Cell<Work> = Cell::new(Work::default()));

  pub(crate) fn add(change: impl FnOnce(&mut Work)) {
    WORK.with(|cell| {
      let mut work = cell.get();
      change(&mut work);
      cell.set(work);
    });
  }

  pub(crate) fn take() -> Work {
    WORK.with(Cell::take)
  }
}

/// Whether `run` still holds the inputs bound to its record: it launched, ended, was withheld for
/// good, or was never asked to stop. A stop before launch, other than the withheld one, releases them.
/// `Dispatcher::all_pending_inputs` and the queued-turn check apply the same rule through this
/// function, so the message rows name the holder the dispatch would.
pub fn run_holds_inputs(run: &RunRecord, runs: &RunFacts) -> StoreResult<bool> {
  let launched = run.pid.is_some() || runs.terminal_outcome(&run.id)?.is_some();
  let withheld = runs.stop_requested(&run.id, Some(&launch_withheld_stop_request_id(&run.id)));
  Ok(launched || withheld || !runs.stop_requested(&run.id, None))
}

/// The part of a message row its event alone states: `seq`, `kind`, `request_id`, `no_wake`,
/// `place`, `digest` and `data`. `state`, `run_id` and `delivered_run` are the facts' to set, so
/// they stay unset here. `input` says the event is an input the task boundary can admit.
pub(crate) fn message_row_static(
  session_id: &str,
  seq: i64,
  event: &ChatEvent,
) -> Option<(MessageRow, bool)> {
  let id = event.get("id").and_then(CompactValue::as_str)?;
  let event_type = event.get("type").and_then(CompactValue::as_str)?;
  // Chat content is no row, whatever fields it carries: the fact scan keeps only its `id` and
  // `type`, so the full event and its stand-in must give the same answer.
  if is_chat_content(event_type, event.get("content").is_some_and(CompactValue::is_string)) {
    return None;
  }
  let input = admits_input(event);
  let request_id = event.get(event_types::REQUEST_ID).and_then(CompactValue::as_str);
  // Inputs and request events are rows; a stop request is one even when it carries no request id.
  if !input && request_id.is_none() && event_type != event_types::RUN_STOP_REQUESTED {
    return None;
  }
  let mut row = MessageRow::new(session_id, id);
  row.seq = seq;
  row.kind = message_kind(event_type).to_string();
  row.request_id = request_id.map(str::to_string);
  row.no_wake = event.get(event_types::NO_WAKE).and_then(CompactValue::as_bool);
  row.place = place_of(event);
  row.digest = event_digest(event);
  row.data = event_data(event);
  #[cfg(test)]
  work::add(|work| work.rows_built += 1);
  Some((row, input))
}

/// The `state` a row's facts give it: `done` for a confirmed or non-input event, `waiting` for a
/// candidate the boundary still admits, `passed_over` for the rest.
pub(crate) fn row_state(
  input: bool,
  id: &str,
  confirmed: &imbl::HashSet<String>,
  candidate: &dyn Fn(&str) -> bool,
) -> &'static str {
  if !input || confirmed.contains(id) {
    "done"
  } else if candidate(id) {
    "waiting"
  } else {
    "passed_over"
  }
}

/// The run a non-input row belongs to: a stop's target, a close request's owner, or the `run_id`
/// field another request carries. An input's run is its holder's, which the facts decide.
pub(crate) fn event_run_id(event: &CompactValue, event_type: &str) -> Option<String> {
  let run = if event_type == event_types::TASK_CLOSE_REQUESTED {
    event
      .get(event_types::OWNER_RUN_ID)
      .and_then(CompactValue::as_str)
      .or_else(|| event.get(event_types::RUN_ID).and_then(CompactValue::as_str))
  } else {
    event.get(event_types::RUN_ID).and_then(CompactValue::as_str)
  };
  run.map(str::to_string)
}

/// The run records the rows' documents parse to. A document that is not a run record holds no inputs the
/// claim rule could name; its row still lands through `run_rows`.
pub(crate) fn records_of(rows: &BTreeMap<String, RunRow>) -> Vec<RunRecord> {
  rows.values().filter_map(|row| serde_json::from_str(&row.doc).ok()).collect()
}

/// The session facts a message row derives from besides its event: the inputs the task boundary still
/// admits, the ids a success confirmed, and the runs that still hold their inputs.
pub(crate) struct MessageFacts<'a> {
  candidates: HashSet<&'a str>,
  confirmed: &'a imbl::HashSet<String>,
  /// input id → the ids of the runs that still hold it, oldest holder first; the last is the holder a
  /// release names.
  holders: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> MessageFacts<'a> {
  /// The facts of `task`'s session: `runs` are the fold's run facts and `records` the session's run
  /// records, which the claim rule reads.
  pub(crate) fn new(
    task: &'a TaskFacts,
    runs: &RunFacts,
    records: &'a [RunRecord],
  ) -> StoreResult<Self> {
    // The runs that still hold their bound inputs, oldest holder first: `started_at`, else the claim
    // time, else the earliest — the order `reply_order` reads a run's receipt by. The last holder of an
    // input is the newest, which a release names.
    let mut ordered: Vec<&RunRecord> = records.iter().collect();
    ordered.sort_by_cached_key(|run| holder_key(run));
    let mut holders: HashMap<&str, Vec<&str>> = HashMap::new();
    for run in ordered {
      if !run_holds_inputs(run, runs)? {
        continue;
      }
      for id in &run.input_event_ids {
        holders.entry(id.as_str()).or_default().push(run.id.as_str());
      }
    }
    // `state` reads the boundary facts alone, the way the audit's column spec gives them: a candidate
    // no success confirmed is `waiting` — held by a run or not, `run_id` says which — and an input the
    // boundary never admitted, or one a close passed over, is `passed_over`. A session that is no task
    // node has no pending inputs, the same guard `all_pending_inputs` answers with, so nothing of its
    // waits.
    let is_task = !(task.boundary_index.is_none() && task.imported_pending_ids.is_empty());
    let candidates: HashSet<&str> = if !is_task {
      HashSet::new()
    } else {
      task.candidate_ids.iter().map(String::as_str).collect()
    };
    Ok(Self { candidates, confirmed: &task.confirmed_input_ids, holders })
  }

  /// The row of one event, or `None` for an event that is no message and no request. `seq` is the
  /// event's place in the log's commit order and `delivered` maps an input id to the run an
  /// `input_delivered` line handed it to.
  pub(crate) fn message_row(
    &self,
    session_id: &str,
    seq: i64,
    event: &ChatEvent,
    delivered: &HashMap<String, String>,
  ) -> Option<MessageRow> {
    let (mut row, input) = message_row_static(session_id, seq, event)?;
    let id = row.id.clone();
    let event_type = event.get("type").and_then(CompactValue::as_str).unwrap_or_default();
    row.state =
      row_state(input, &id, self.confirmed, &|id| self.candidates.contains(id)).to_string();
    row.run_id = if input {
      self.holders.get(id.as_str()).and_then(|runs| runs.last()).map(|run| run.to_string())
    } else {
      event_run_id(event, event_type)
    };
    row.delivered_run = delivered.get(id.as_str()).cloned();
    Some(row)
  }
}

/// The session's message rows, keyed by event id, in the log's commit order (`seq`). `task` and `runs`
/// are the fold's facts; `records` are the session's run records, which the claim rule reads.
pub(crate) fn message_rows(
  session_id: &str,
  task: &TaskFacts,
  runs: &RunFacts,
  records: &[RunRecord],
) -> StoreResult<BTreeMap<String, MessageRow>> {
  let facts = MessageFacts::new(task, runs, records)?;
  // The run each `input_delivered` line hands its input to; a later line replaces an earlier one. It is
  // collected in the same walk as the rows — a delivery can land after its input's row was built, so the
  // rows' `delivered_run` is filled from the complete map once the walk ends.
  let mut delivered: HashMap<String, String> = HashMap::new();
  let mut rows = BTreeMap::new();
  let mut seq = 0i64;
  task.events_by_id.for_each(|event| {
    if event.get("type").and_then(CompactValue::as_str) == Some(event_types::INPUT_DELIVERED)
      && let (Some(input), Some(run)) = (
        event.get(event_types::INPUT_EVENT_ID).and_then(CompactValue::as_str),
        event.get(event_types::RUN_ID).and_then(CompactValue::as_str),
      )
    {
      delivered.insert(input.to_string(), run.to_string());
    }
    if let Some(row) = facts.message_row(session_id, seq, event, &delivered) {
      rows.insert(row.id.clone(), row);
    }
    seq += 1;
  });
  for row in rows.values_mut() {
    row.delivered_run = delivered.get(row.id.as_str()).cloned();
  }
  Ok(rows)
}

/// The stored message rows a change can touch, as its caller read them.
pub(crate) struct StoredMessages<'a> {
  /// The session's `waiting` rows, in `seq` order.
  pub waiting: &'a [MessageRow],
  /// One stored row by event id, or `None` when the session holds no such row.
  pub get: &'a dyn Fn(&str) -> Option<MessageRow>,
}

/// The order two holders of one input compare by: `started_at`, else the claim time, else the earliest,
/// then the run id. The greatest is the holder a row names.
pub(crate) type HolderKey = (Option<UtcDateTime>, String);

pub(crate) fn holder_key(run: &RunRecord) -> HolderKey {
  (run.started_at.or(run.claimed_at), run.id.clone())
}

/// The newest run in `rows` that still holds `id`.
pub(crate) fn newest_holder(
  rows: &BTreeMap<String, RunRow>,
  runs: &RunFacts,
  id: &str,
) -> StoreResult<Option<String>> {
  RunDocs::new(rows, runs).holder(id)
}

/// The run rows' records, parsed lazily: a document is parsed at most once per pass, and only when it
/// can name an input the change touches.
struct RunDocs<'a> {
  rows: &'a BTreeMap<String, RunRow>,
  runs: &'a RunFacts,
  parsed: HashMap<String, Option<RunRecord>>,
}

impl<'a> RunDocs<'a> {
  fn new(rows: &'a BTreeMap<String, RunRow>, runs: &'a RunFacts) -> Self {
    Self { rows, runs, parsed: HashMap::new() }
  }

  /// The parsed record of the run row `run_id`, or `None` when the session holds no such run.
  fn record(&mut self, run_id: &str) -> Option<&RunRecord> {
    if !self.parsed.contains_key(run_id) {
      let record = self.rows.get(run_id).and_then(|row| serde_json::from_str(&row.doc).ok());
      self.parsed.insert(run_id.to_string(), record);
    }
    self.parsed.get(run_id).and_then(Option::as_ref)
  }

  /// The input ids the run `run_id`'s record binds.
  fn inputs_of(&mut self, run_id: &str) -> Vec<String> {
    self.record(run_id).map(|record| record.input_event_ids.clone()).unwrap_or_default()
  }

  /// The newest run still holding `id`, by the order `MessageFacts` gives its holders: `started_at`,
  /// else the claim time, else the earliest, then the run id. Only the rows whose document names the
  /// id are parsed.
  fn holder(&mut self, id: &str) -> StoreResult<Option<String>> {
    let runs = self.runs;
    let mut best: Option<HolderKey> = None;
    let rows = self.rows;
    for (run_key, _) in rows.iter().filter(|(_, row)| row.doc.contains(id)) {
      let Some(record) = self.record(run_key) else { continue };
      if !record.input_event_ids.iter().any(|input| input == id) || !run_holds_inputs(record, runs)?
      {
        continue;
      }
      let key = holder_key(record);
      if best.as_ref().is_none_or(|held| key > *held) {
        best = Some(key);
      }
    }
    Ok(best.map(|(_, run)| run))
  }
}

/// The rows one change altered, each whole: the rows of the indexed events `delta` adds, and the
/// stored rows whose `state`, `run_id` or `delivered_run` the change can move. `delta` holds the
/// indexed events the stored `msg_sig` position does not cover yet, in log order, and `first_seq`
/// is the index place of `delta[0]`. The caller writes a returned row only when it differs from the
/// stored one.
///
/// The change's own names come first: the deliveries, the confirmations, the inputs of every run a
/// run fact names, the inputs the database holds as `waiting`, and the inputs a repopulating import
/// makes waiting again. An id in 2 to 5 without a stored row is no message of this session and is
/// skipped.
pub(crate) fn changed_message_rows(
  session_id: &str,
  task: &TaskFacts,
  runs: &RunFacts,
  run_rows: &BTreeMap<String, RunRow>,
  stored: &StoredMessages<'_>,
  delta: &[SharedChatEvent],
  first_seq: i64,
) -> StoreResult<Vec<MessageRow>> {
  // `state` reads the boundary facts alone, the way `MessageFacts` reads them: a session that is no
  // task node has no pending inputs, so nothing of its waits.
  let is_task = !(task.boundary_index.is_none() && task.imported_pending_ids.is_empty());
  let confirmed = &task.confirmed_input_ids;
  let candidate = |id: &str| is_task && task.candidate_ids.contains(id);
  let mut delivered: HashMap<String, String> = HashMap::new();
  let mut affected: HashSet<String> = HashSet::new();
  let mut last_import: Vec<String> = Vec::new();
  let mut docs = RunDocs::new(run_rows, runs);

  for event in delta {
    let event = event.as_ref();
    match event.get("type").and_then(CompactValue::as_str) {
      Some(event_types::INPUT_DELIVERED) => {
        if let (Some(input), Some(run)) = (
          event.get(event_types::INPUT_EVENT_ID).and_then(CompactValue::as_str),
          event.get(event_types::RUN_ID).and_then(CompactValue::as_str),
        ) {
          delivered.insert(input.to_string(), run.to_string());
          affected.insert(input.to_string());
        }
      }
      Some(event_types::RUN_FINISHED) => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          for id in docs.inputs_of(run_id) {
            affected.insert(id);
          }
          if event.get("outcome").and_then(CompactValue::as_str)
            == Some(RunOutcomeKind::Success.as_str())
            && let Some(ids) =
              event.get(event_types::INPUT_EVENT_IDS).and_then(CompactValue::as_array)
          {
            affected.extend(ids.iter().filter_map(|id| id.as_str().map(str::to_string)));
          }
        }
      }
      Some(event_types::TASK_INPUT_ACKNOWLEDGED) | Some(event_types::LISTENER_MOVED) => {
        if let Some(ids) = event.get(event_types::INPUT_IDS).and_then(CompactValue::as_array) {
          affected.extend(ids.iter().filter_map(|id| id.as_str().map(str::to_string)));
        }
      }
      Some(event_types::RUN_LAUNCH_WITHHELD) | Some(event_types::RUN_STOP_REQUESTED) => {
        if let Some(run_id) = event.get(event_types::RUN_ID).and_then(CompactValue::as_str) {
          for id in docs.inputs_of(run_id) {
            affected.insert(id);
          }
        }
      }
      Some(event_types::TASK_IMPORTED) => {
        last_import = imported_pending_input_ids(event)?.into_iter().map(str::to_string).collect();
      }
      // A reopen sets the boundary without clearing the candidates, so inputs of a session that had none (a
      // clone's start) turn waiting with no event that names them. After a close the set is empty.
      Some(event_types::TASK_REOPENED) => affected.extend(task.candidate_ids.iter().cloned()),
      _ => {}
    }
  }

  // The rows the delta's own events state.
  let mut written: HashSet<String> = HashSet::new();
  let mut rows: Vec<MessageRow> = Vec::new();
  for (index, event) in delta.iter().enumerate() {
    let event = event.as_ref();
    let Some((mut row, input)) = message_row_static(session_id, first_seq + index as i64, event)
    else {
      continue;
    };
    let id = row.id.clone();
    let event_type = event.get("type").and_then(CompactValue::as_str).unwrap_or_default();
    row.state = row_state(input, &id, confirmed, &candidate).to_string();
    row.run_id = if input { docs.holder(&id)? } else { event_run_id(event, event_type) };
    row.delivered_run = delivered.get(id.as_str()).cloned();
    written.insert(id);
    rows.push(row);
  }

  // The stored waiting rows — a close, a reopen, a clone start or an import changes them without
  // naming them — and the inputs a repopulating import makes waiting again.
  for row in stored.waiting {
    affected.insert(row.id.clone());
  }
  for id in &last_import {
    if candidate(id) && !confirmed.contains(id) {
      affected.insert(id.clone());
    }
  }
  affected.retain(|id| !written.contains(id));

  // The stored rows whose changeable columns the change can move.
  let mut affected_ids: Vec<String> = affected.into_iter().collect();
  affected_ids.sort();
  for id in affected_ids {
    let Some(stored_row) = (stored.get)(&id) else { continue };
    let Some(found) = task.events_by_id.find_event(&id) else { continue };
    let event = found.as_ref();
    let input = admits_input(event);
    let state = row_state(input, &id, confirmed, &candidate);
    let run_id = if input { docs.holder(&id)? } else { stored_row.run_id.clone() };
    let delivered_run =
      delivered.get(id.as_str()).cloned().or_else(|| stored_row.delivered_run.clone());
    if state != stored_row.state
      || run_id != stored_row.run_id
      || delivered_run != stored_row.delivered_run
    {
      let mut row = stored_row;
      row.state = state.to_string();
      row.run_id = run_id;
      row.delivered_run = delivered_run;
      rows.push(row);
    }
  }
  Ok(rows)
}

/// Where a session's message rows stand in its history: the fold's covered lines, the indexed
/// events and the last indexed id's hash. `msg_sig` carries it, so a live change names the rows it
/// moved without re-deriving the session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MessagePosition {
  /// The fold's `covered`: every parsed event line, indexed or not.
  pub lines: usize,
  /// The indexed events: the unique string ids, first occurrences.
  pub events: usize,
  /// `event_id_hash` of the last indexed event's id; 0 when the index is empty.
  pub last: u64,
}

impl MessagePosition {
  /// The position of `task`'s fold.
  pub(crate) fn of(task: &TaskFacts) -> Self {
    Self {
      lines: task.covered,
      events: task.events_by_id.len(),
      last: task.events_by_id.last_id_hash(),
    }
  }
}

/// The position hash of one indexed event's id.
pub(crate) fn event_hash(event: &ChatEvent) -> u64 {
  event.get("id").and_then(CompactValue::as_str).map_or(0, event_id_hash)
}

/// A stored `msg_sig`: the position the rows cover and the hash of the marks they were written under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MessageSig {
  pub position: MessagePosition,
  pub marks: u64,
}

/// Parse a `msg_sig` of this version's form `m3:<lines>:<events>:<last id hash>:<marks hash>`.
/// `None` for an older version's text and anything else, which owes a whole derivation.
pub(crate) fn parse_message_sig(text: &str) -> Option<MessageSig> {
  let mut parts = text.split(':');
  if parts.next()? != "m3" {
    return None;
  }
  let position = MessagePosition {
    lines: parts.next()?.parse().ok()?,
    events: parts.next()?.parse().ok()?,
    last: u64::from_str_radix(parts.next()?, 16).ok()?,
  };
  let marks = u64::from_str_radix(parts.next()?, 16).ok()?;
  if parts.next().is_some() {
    return None;
  }
  Some(MessageSig { position, marks })
}

/// The `msg_sig` text of `position` written under `marks`. The leading `m3` versions the
/// derivation: a change to what the rows hold bumps it and re-derives every session once.
pub(crate) fn message_sig_text(position: &MessagePosition, marks: u64) -> String {
  format!("m3:{}:{}:{:016x}:{:016x}", position.lines, position.events, position.last, marks)
}

/// One mark's share of [`marks_hash`]: a hash of its tag and text, so each mark replaces its own.
pub(crate) fn mark_part(tag: &str, mark: &Option<FileMark>) -> u64 {
  let text = mark.map_or_else(|| "-".to_string(), |mark| mark.to_string());
  u64::from_str_radix(&sha256_hex(&format!("{tag}{text}"))[..16], 16).unwrap_or(0)
}

/// One run's share of [`marks_hash`], replaceable on its own: a run pass swaps it when the run's
/// mark moves, without reading the session's other marks.
pub(crate) fn run_mark_part(run_id: &str, mark: &Option<FileMark>) -> u64 {
  mark_part(&format!("run:{run_id}="), mark)
}

/// The hash of every mark the message rows derive from: the session row's three and each run row's,
/// XORed so one mark's share is replaced without reading the others.
pub(crate) fn marks_hash(session: &SessionRow, runs: &[RunRow]) -> u64 {
  let mut hash = mark_part("meta:", &session.meta_sig)
    ^ mark_part("log:", &session.log_sig)
    ^ mark_part("runs:", &session.runs_sig);
  for run in runs {
    hash ^= run_mark_part(&run.id, &run.file_sig);
  }
  hash
}

/// Store the `msg_sig` of the session's rows as this transaction holds them, stamped at `position`;
/// called after its message rows were written.
pub(crate) fn stamp_message_sig(
  tx: &mut Tx<'_>,
  id: &str,
  position: MessagePosition,
) -> charliebot_state_db::Result<()> {
  let Some(mut session) = tx.get_session(id)? else { return Ok(()) };
  let sig = message_sig_text(&position, marks_hash(&session, &tx.session_runs(id)?));
  if session.msg_sig.as_deref() != Some(sig.as_str()) {
    session.msg_sig = Some(sig);
    tx.upsert_session(&session)?;
  }
  Ok(())
}

/// The kind a row's event type maps to: the audit's names for the common kinds, the event's own type
/// for every other request the log carried.
fn message_kind(event_type: &str) -> &str {
  match event_type {
    event_types::USER | event_types::DRAFT_SENT => "user",
    event_types::AGENT_MESSAGE => "agent",
    event_types::SCHEDULED_TRIGGER => "trigger",
    event_types::CHILD_REPORT => "report",
    event_types::RUN_STOP_REQUESTED => "stop",
    event_types::TASK_CLOSE_REQUESTED => "close_request",
    event_types::TASK_CLOSED => "close",
    event_types::TASK_REOPENED => "reopen",
    event_types::TASK_INPUT_ACKNOWLEDGED => "input_ack",
    event_types::DISCORD_REPLY
    | event_types::SLACK_REPLY
    | event_types::FEISHU_REPLY
    | event_types::WEB_REPLY => "outside_reply",
    other => other,
  }
}

/// The chat place a message sits at: the `place` field of the platform block that carries one, as a
/// listener arrival or a move back-fill writes it.
fn place_of(event: &CompactValue) -> Option<String> {
  event.as_object()?.iter().find_map(|entry| {
    entry.value.get(event_types::LISTENER_PLACE).and_then(CompactValue::as_str).map(str::to_string)
  })
}

/// The hash of what `replay_request_event` compares — the type, the content, the request id and every
/// field outside the request-event core — so a repeated request id with other content digests
/// differently and the boundary refuses it.
fn event_digest(event: &CompactValue) -> String {
  let value = event.to_value();
  let Some(fields) = value.as_object() else {
    return sha256_hex(&json_dumps(&Value::Null, &JINJA_TOJSON));
  };
  let mut extra = Map::new();
  for (key, field) in fields {
    if !REQUEST_EVENT_CORE_FIELDS.contains(&key.as_str()) {
      extra.insert(key.clone(), field.clone());
    }
  }
  let request = json!({
    "content": value.get("content"),
    "extra": Value::Object(extra),
    (event_types::REQUEST_ID): value.get(event_types::REQUEST_ID),
    "type": value.get("type"),
  });
  sha256_hex(&json_dumps(&request, &JINJA_TOJSON))
}

/// The event's remaining fields as JSON, its content left to the chat file the row's `text` names.
fn event_data(event: &CompactValue) -> String {
  let mut value = event.to_value();
  if let Value::Object(fields) = &mut value {
    fields.remove("content");
  }
  json_dumps(&value, &JINJA_TOJSON)
}
