//! The message rows a session's files state: one row per input, request and lifecycle fact of the chat
//! log, derived by the one function the import, the live writer, the start comparison and `state check`
//! share. `state` and `run_id` follow the claim rule the dispatcher applies, which `run_holds_inputs`
//! shares with `all_pending_inputs`, so a row is waiting and unheld exactly when the pending-input read
//! returns it.

use std::collections::{BTreeMap, HashMap, HashSet};

use charliebot_core::event_types;
use charliebot_core::text_repr::{JINJA_TOJSON, json_dumps, sha256_hex};
use charliebot_state_db::{MessageRow, RunRow, SessionRow, Tx};
use serde_json::{Map, Value, json};

use crate::StoreResult;
use crate::compact::CompactValue;
use crate::control_events::REQUEST_EVENT_CORE_FIELDS;
use crate::event_types::ChatEvent;
use crate::run_facts::{RunFacts, launch_withheld_stop_request_id};
use crate::run_record::RunRecord;
use crate::task_tree::admits_input;
use crate::task_tree_state::TaskFacts;

/// Whether `run` still holds the inputs bound to its record: it launched, ended, was withheld for
/// good, or was never asked to stop. A stop before launch, other than the withheld one, releases them.
/// `Dispatcher::all_pending_inputs` and the queued-turn check apply the same rule through this
/// function, so the message rows name the holder the dispatch would.
pub fn run_holds_inputs(run: &RunRecord, runs: &RunFacts) -> StoreResult<bool> {
  let launched = run.pid.is_some() || runs.terminal_outcome(&run.id)?.is_some();
  let withheld = runs.stop_requested(&run.id, Some(&launch_withheld_stop_request_id(&run.id)));
  Ok(launched || withheld || !runs.stop_requested(&run.id, None))
}

/// The `msg_sig` of a session whose message rows match its stored rows: the hash of the file marks the
/// session row and its run rows hold. Every write of message rows stores it from those same rows. A
/// live writer, and a release that knows no message rows, move a mark and leave `msg_sig`, so a
/// mismatch owes a re-derivation. A match is not enough on its own: the stored marks may lag the
/// files, which the reader of the rows checks. The leading `m1` versions the derivation: a change to what the rows hold bumps it and re-derives every
/// session once.
pub(crate) fn message_sig<'a>(
  session: &SessionRow,
  runs: impl IntoIterator<Item = &'a RunRow>,
) -> String {
  let mut text = String::from("m1");
  for mark in [session.meta_sig, session.log_sig, session.runs_sig] {
    text.push('|');
    text.push_str(&mark.map_or_else(|| "-".to_string(), |mark| mark.to_string()));
  }
  let mut marks: Vec<(&str, String)> =
    runs.into_iter().filter_map(|run| Some((run.id.as_str(), run.file_sig?.to_string()))).collect();
  marks.sort();
  for (id, mark) in marks {
    text.push('|');
    text.push_str(id);
    text.push('=');
    text.push_str(&mark);
  }
  sha256_hex(&text)
}

/// Store the `msg_sig` of the session's rows as this transaction holds them; called after its message
/// rows were written.
pub(crate) fn stamp_message_sig(tx: &mut Tx<'_>, id: &str) -> charliebot_state_db::Result<()> {
  let Some(mut session) = tx.get_session(id)? else { return Ok(()) };
  let sig = Some(message_sig(&session, &tx.session_runs(id)?));
  if session.msg_sig != sig {
    session.msg_sig = sig;
    tx.upsert_session(&session)?;
  }
  Ok(())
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
    ordered.sort_by(|a, b| {
      (a.started_at.or(a.claimed_at), a.id.as_str())
        .cmp(&(b.started_at.or(b.claimed_at), b.id.as_str()))
    });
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
      task
        .input_candidates
        .iter()
        .filter_map(|event| event.get("id").and_then(CompactValue::as_str))
        .collect()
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
    let id = event.get("id").and_then(CompactValue::as_str)?;
    let event_type = event.get("type").and_then(CompactValue::as_str)?;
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
    row.state = if !input || self.confirmed.contains(id) {
      "done"
    } else if self.candidates.contains(id) {
      "waiting"
    } else {
      "passed_over"
    }
    .to_string();
    row.run_id = message_run_id(event, event_type, input, id, &self.holders);
    row.delivered_run = delivered.get(id).cloned();
    row.no_wake = event.get(event_types::NO_WAKE).and_then(CompactValue::as_bool);
    row.place = place_of(event);
    row.digest = event_digest(event);
    row.data = event_data(event);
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

/// The run a row belongs to: an input's newest holder, a stop's target, a close request's owner, or the
/// `run_id` field another request carries.
fn message_run_id(
  event: &CompactValue,
  event_type: &str,
  input: bool,
  id: &str,
  holders: &HashMap<&str, Vec<&str>>,
) -> Option<String> {
  if input {
    return holders.get(id).and_then(|runs| runs.last()).map(|run| run.to_string());
  }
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
