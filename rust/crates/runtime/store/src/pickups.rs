//! When a run took a user message, as the page shows it.
//!
//! A message that a running turn receives takes the time of its delivery row (`input_receipts`). A message that waited
//! for the next run has no such row: the run took it when it started, which its run record holds with the input ids.
//! Nothing here is stored. Each page answer reads the run records, a launch announces its own inputs to open pages, and
//! a socket's replay repeats the launches that its page may have missed.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::input_receipts::PICKED_UP_AT;
use crate::metadata::UtcDateTime;
use crate::run_record::RunRecord;
use crate::{Store, StoreResult};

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

impl Store {
  /// Add [`PICKED_UP_AT`] to each user message of a page answer's message arrays `fields` that a run took at its start.
  /// The earliest such run counts: a retry takes the same inputs again. A run that started before the message arrived
  /// received it mid-turn, so its start is not the pick-up.
  pub fn insert_pickups(
    &self,
    session_id: &str,
    answer: &mut Value,
    fields: &[&str],
  ) -> StoreResult<()> {
    if untimed_user_messages(answer, fields).next().is_none() {
      return Ok(());
    }
    let mut starts: HashMap<String, UtcDateTime> = HashMap::new();
    for run in self.list_run_records_sync(session_id)? {
      let Some(started_at) = run.started_at else { continue };
      for id in run.input_event_ids {
        let earliest = starts.entry(id).or_insert(started_at);
        *earliest = (*earliest).min(started_at);
      }
    }
    for message in untimed_user_messages(answer, fields) {
      let Some(&started_at) = message["id"].as_str().and_then(|id| starts.get(id)) else {
        continue;
      };
      let arrived = message["timestamp"].as_str().and_then(|text| UtcDateTime::parse(text).ok());
      if arrived.is_some_and(|arrived| arrived <= started_at) {
        message[PICKED_UP_AT] = json!(started_at);
      }
    }
    Ok(())
  }

  /// The pick-up frames of the runs that started at or after `since`, or of every run when `since` is `None`. A socket
  /// replay sends them because a launch's frames are live only, and the message they name can lie before its cursor.
  pub fn pickup_frames_since(
    &self,
    session_id: &str,
    since: Option<UtcDateTime>,
  ) -> StoreResult<Vec<Value>> {
    Ok(
      self
        .list_run_records_sync(session_id)?
        .iter()
        .filter(|run| since.is_none_or(|since| run.started_at.is_some_and(|at| at >= since)))
        .flat_map(pickup_frames_of)
        .collect(),
    )
  }
}
