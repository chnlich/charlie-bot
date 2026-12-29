//! When a run took a user message, as the page shows it.
//!
//! A message that a running turn receives takes the time of its delivery row (`input_receipts`). A message that waited
//! for the next run has no such row: the run took it when it started. The log's turn-end rows name the run and its
//! inputs, so only the record of that run is read, for its start. A message waited when the first turn end logged after
//! it belongs to another run; no other message is looked up. So a message that waited while no turn ended (behind a
//! compaction) shows its time only live: after a reload no other turn's text stands between it and its answer, which
//! the mark would explain. A running turn has no end row yet, and its launch ([`Store::note_live_run`]) holds its
//! inputs in memory. Nothing here is stored, and no run directory is listed.

use std::collections::{HashMap, HashSet};

use charliebot_core::event_types::{EVENT_INDEX, MASTER_DONE, RUN_FINISHED, RUN_ID, USER};
use serde_json::{Value, json};

use crate::event_types::ChatEvent;
use crate::input_receipts::{PICKED_UP_AT, master_done_input_event_ids};
use crate::metadata::UtcDateTime;
use crate::run_record::RunRecord;
use crate::{CompactValue, Store, StoreResult};

/// The live frame that gives an open page one message's pick-up time.
const MESSAGE_PICKUP: &str = "message_pickup";

/// The frames that announce the inputs `run` took when it started.
pub(crate) fn pickup_frames_of(run: &RunRecord) -> Vec<Value> {
  let Some(started_at) = run.started_at else { return Vec::new() };
  run
    .input_event_ids
    .iter()
    .map(|id| json!({"type": MESSAGE_PICKUP, "id": id, (PICKED_UP_AT): started_at}))
    .collect()
}

/// The user messages of `answer`'s message arrays `fields` that no delivery row timed.
fn untimed_user_messages<'a>(
  answer: &'a mut Value,
  fields: &'a [&str],
) -> impl Iterator<Item = &'a mut Value> {
  answer
    .as_object_mut()
    .into_iter()
    .flat_map(|object| object.iter_mut())
    .filter(|(key, _)| fields.contains(&key.as_str()))
    .filter_map(|(_, messages)| messages.as_array_mut())
    .flatten()
    .filter(|message| message["role"] == "user" && message.get(PICKED_UP_AT).is_none())
}

/// The run records that the look-up of one message reads, in the order of the log. A message that none of these runs
/// started shows no pick-up time, however many retries followed.
const RECORDS_PER_MESSAGE: usize = 3;

/// The log lines that a deep page reads forward for the turn ends of its messages.
const FORWARD_LINES: usize = 512;

/// One turn-end row of the log.
struct TurnEnd {
  run_id: String,
  at: UtcDateTime,
  inputs: Vec<String>,
}

impl TurnEnd {
  /// The row of `event`, or `None` for an event that ends no run's turn.
  fn of(event: &ChatEvent) -> Option<Self> {
    let text = |key: &str| event.get(key).and_then(CompactValue::as_str);
    if !matches!(text("type"), Some(MASTER_DONE | RUN_FINISHED)) {
      return None;
    }
    Some(Self {
      run_id: text(RUN_ID)?.to_string(),
      at: UtcDateTime::parse(text("timestamp")?).ok()?,
      inputs: master_done_input_event_ids(event),
    })
  }

  fn names(&self, id: &str) -> bool {
    self.inputs.iter().any(|input| input == id)
  }
}

/// The starts of the runs that one answer looks up, each record read once. A run whose record this session lacks (a
/// fork's copied history) and a run that never launched have none.
struct Starts<'a> {
  store: &'a Store,
  session_id: &'a str,
  read: HashMap<String, Option<UtcDateTime>>,
}

impl Starts<'_> {
  fn of(&mut self, run_id: &str) -> StoreResult<Option<UtcDateTime>> {
    if let Some(&start) = self.read.get(run_id) {
      return Ok(start);
    }
    let start = self.store.read_run_sync(self.session_id, run_id)?.and_then(|run| run.started_at);
    self.read.insert(run_id.to_string(), start);
    Ok(start)
  }

  /// Mark the waited messages that the turn ends `ends`, or the running turn `live`, give a start. False when a waited
  /// message has neither a start nor [`RECORDS_PER_MESSAGE`] runs that never started, so more rows could give one.
  fn mark(
    &mut self,
    answer: &mut Value,
    fields: &[&str],
    ends: &[TurnEnd],
    live: Option<&RunRecord>,
  ) -> StoreResult<bool> {
    let mut settled = true;
    for message in untimed_user_messages(answer, fields) {
      let (Some(id), Some(arrived)) = (message["id"].as_str(), arrival(message)) else { continue };
      let after = &ends[ends.partition_point(|end| end.at < arrived)..];
      let Some(first) = after.first() else { continue };
      if after.iter().any(|end| end.run_id == first.run_id && end.names(id)) {
        continue;
      }
      let mut tried: Vec<&str> = Vec::new();
      let mut started = None;
      for end in after.iter().filter(|end| end.names(id)) {
        if tried.contains(&end.run_id.as_str()) {
          continue;
        }
        tried.push(&end.run_id);
        started = self.of(&end.run_id)?;
        if started.is_some() || tried.len() == RECORDS_PER_MESSAGE {
          break;
        }
      }
      if started.is_none() && tried.len() < RECORDS_PER_MESSAGE {
        started = live
          .filter(|run| run.input_event_ids.iter().any(|input| input == id))
          .and_then(|run| run.started_at);
        settled &= started.is_some();
      }
      if let Some(started) = started.filter(|started| arrived <= *started) {
        message[PICKED_UP_AT] = json!(started);
      }
    }
    Ok(settled)
  }
}

impl Store {
  /// Add [`PICKED_UP_AT`] to each user message of a page answer's message arrays `fields` that waited for a later run.
  /// The earliest run that started counts: a retry takes the same inputs again. A run that started before the message
  /// arrived received it mid-turn, so its start is not the pick-up.
  pub fn insert_pickups(
    &self,
    session_id: &str,
    answer: &mut Value,
    fields: &[&str],
  ) -> StoreResult<()> {
    let oldest = untimed_user_messages(answer, fields).filter_map(|message| arrival(message)).min();
    let Some(oldest) = oldest else { return Ok(()) };
    let mut starts = Starts { store: self, session_id, read: HashMap::new() };
    // The forward lines can end before the retry that started, so they settle an answer only when they give each
    // waited message its start or its last record. The running turn is later than every line, so only the walk from
    // the log's end asks it.
    if let Some(ends) = self.turn_ends_forward(session_id, answer, fields)?
      && starts.mark(answer, fields, &ends, None)?
    {
      return Ok(());
    }
    let ends = self.turn_ends_since(session_id, Some(oldest))?;
    starts.mark(answer, fields, &ends, self.live_run(session_id).as_ref())?;
    Ok(())
  }

  /// The pick-up frames a socket replay repeats, because a launch's frames are live only and the message they name can
  /// lie before the cursor: those of the waited messages that the running turn, if it started at or after `since`, and
  /// the turns ended after `since`, or ever when `since` is `None`, received.
  pub fn pickup_frames_since(
    &self,
    session_id: &str,
    since: Option<UtcDateTime>,
  ) -> StoreResult<Vec<Value>> {
    let mut taken: Vec<String> = self
      .turn_ends_since(session_id, since)?
      .into_iter()
      // A turn that ended at the newest event the page holds started before it, so the page got its launch.
      .filter(|end| since.is_none_or(|since| end.at > since))
      .flat_map(|end| end.inputs)
      .collect();
    if let Some(run) = self.live_run(session_id)
      && since.is_none_or(|since| run.started_at.is_some_and(|at| at >= since))
    {
      taken.extend(run.input_event_ids);
    }
    let messages = self.user_messages_by_ids(session_id, &taken)?;
    // The page rule then picks the waited ones.
    let mut page = json!({"messages": messages});
    self.insert_pickups(session_id, &mut page, &["messages"])?;
    Ok(
      page["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message.get(PICKED_UP_AT).is_some())
        .map(|message| json!({"type": MESSAGE_PICKUP, "id": message["id"], (PICKED_UP_AT): message[PICKED_UP_AT]}))
        .collect(),
    )
  }

  /// The user messages among `ids`, as a page holds them. The walk reads back from the log's end only to the oldest of
  /// them, so the ids that name other events, which the task index tells apart, must not be waited for.
  fn user_messages_by_ids(&self, session_id: &str, ids: &[String]) -> StoreResult<Vec<Value>> {
    if ids.is_empty() {
      return Ok(Vec::new());
    }
    let facts = self.node_facts(session_id)?;
    // A history whose task facts do not fold names no types: the walk then reads it whole.
    let task = facts.task().ok();
    let is_user = |id: &str| {
      task.is_none_or(|task| {
        let event = task.events_by_id.find_event(id);
        event.is_some_and(|event| event.get("type").and_then(CompactValue::as_str) == Some(USER))
      })
    };
    let mut wanted: HashSet<&str> =
      ids.iter().map(String::as_str).filter(|id| is_user(id)).collect();
    let mut messages = Vec::new();
    if wanted.is_empty() {
      return Ok(messages);
    }
    self.newest_chat_fact_sync(session_id, &[USER], |event| {
      let text = |key: &str| event.get(key).and_then(CompactValue::as_str);
      if let Some(id) = text("id")
        && wanted.remove(id)
      {
        messages.push(json!({"role": USER, "id": id, "timestamp": text("timestamp")}));
      }
      wanted.is_empty().then_some(())
    })?;
    Ok(messages)
  }

  /// The turn-end rows of the lines that follow the oldest untimed message, for a page that lies deep in the log, where
  /// reading back from the end costs the whole stretch after it. `None` when the page lies near the end, names no line,
  /// or these lines leave one of its messages unnamed.
  fn turn_ends_forward(
    &self,
    session_id: &str,
    answer: &mut Value,
    fields: &[&str],
  ) -> StoreResult<Option<Vec<TurnEnd>>> {
    let lines = untimed_user_messages(answer, fields).map(|message| message[EVENT_INDEX].as_u64());
    let Some(Some(first)) = lines.min() else { return Ok(None) };
    let start = usize::try_from(first).expect("an event index fits usize");
    if start + FORWARD_LINES >= self.get_chat_event_count_sync(session_id)? {
      return Ok(None);
    }
    let (events, _) =
      self.load_chat_events_range_indexed(session_id, start, start + FORWARD_LINES)?;
    let ends: Vec<TurnEnd> = events.iter().filter_map(TurnEnd::of).collect();
    let named = untimed_user_messages(answer, fields)
      .all(|message| message["id"].as_str().is_some_and(|id| ends.iter().any(|end| end.names(id))));
    Ok(named.then_some(ends))
  }

  /// The log's turn-end rows from `since` on, oldest first, with one older row of another run; every end row
  /// when `since` is `None`. The walk reads back from the log's end, so a recent page costs only the lines after it.
  fn turn_ends_since(
    &self,
    session_id: &str,
    since: Option<UtcDateTime>,
  ) -> StoreResult<Vec<TurnEnd>> {
    let mut ends: Vec<TurnEnd> = Vec::new();
    self.newest_chat_fact_sync(session_id, &[MASTER_DONE, RUN_FINISHED], |event| {
      let end = TurnEnd::of(&event)?;
      let past = since.is_some_and(|since| end.at < since)
        && ends.last().is_some_and(|newer| newer.run_id != end.run_id);
      ends.push(end);
      past.then_some(())
    })?;
    ends.reverse();
    Ok(ends)
  }
}

/// The time a message was logged.
fn arrival(message: &Value) -> Option<UtcDateTime> {
  message["timestamp"].as_str().and_then(|text| UtcDateTime::parse(text).ok())
}
