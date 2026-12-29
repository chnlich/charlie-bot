//! The status clicks of a user message. Each click names one Waiting on you item by its id and carries the button it
//! pressed: the first `↳` line directly below the click's `▸` line. The task fold keeps one click record per item, and
//! an append reads the same lines to mark the session's sidebar row for a fresh probe.

use charliebot_core::event_types;
use serde_json::{Value, json};

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::metadata::UtcDateTime;
use crate::waiting_item_id::valid_item_id;
use crate::{StoreError, StoreResult};

/// The label of the done click. A done record is final: no later click on its item replaces it.
const DONE_LABEL: &str = "Done";
/// The label of the reply click. It closes its item as a done click does, and a later Explain, Rewrite, Consolidate or
/// Update click on the item leaves it closed.
const REPLY_LABEL: &str = "Reply";
/// The label of the record a complete page answer writes for each item it closes. It closes its item as a reply click
/// does: the item stays closed until its text, context or link changes and gives it a new id.
const ANSWER_LABEL: &str = "Answer";
/// The header line of a status click message.
const HEADER: &str = "[Status · Waiting on you]";
/// The mark that opens an answer line below a click line.
const ANSWER_MARK: &str = "↳";
/// The most click records one session keeps; the newest ones stay.
pub(crate) const MAX_CLICKED_WAITING_ITEMS: usize = 64;

/// One click on a Waiting on you item: the item's id, the label of the button pressed and the time of the message that
/// carried the click. A session keeps at most one record per item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClickRecord {
  pub item_id: String,
  pub label: String,
  /// The message's time; `None` for a message that carries no time.
  pub at: Option<UtcDateTime>,
}

impl ClickRecord {
  /// Whether the click is a done click, whose record no later click replaces.
  pub fn is_done(&self) -> bool {
    self.label == DONE_LABEL
  }

  /// Whether the click closes its item: a done click, a reply click or a page answer.
  pub fn closes_item(&self) -> bool {
    self.label == DONE_LABEL || self.label == REPLY_LABEL || self.label == ANSWER_LABEL
  }
}

/// Fold the status clicks of one user message into a session's click records.
pub(crate) fn fold_click_message(
  records: &mut Vec<ClickRecord>,
  event: &ChatEvent,
  session_id: &str,
) -> StoreResult<()> {
  for click in status_waiting_clicks(event, session_id)? {
    record_click(records, click);
  }
  for click in answered_item_clicks(event)? {
    record_click(records, click);
  }
  Ok(())
}

/// The `Answer` records of an event's `answered_items` field: one per item id the server computed for a complete
/// page answer, or, on a take-over's `clone_start` marker, per item the replaced session had closed. A malformed field names no record, so a hand-edited log cannot close an item it does not list.
pub(crate) fn answered_item_clicks(event: &ChatEvent) -> StoreResult<Vec<ClickRecord>> {
  let Some(items) = event.get(event_types::ANSWERED_ITEMS).and_then(CompactValue::as_array) else {
    return Ok(Vec::new());
  };
  let timestamp = event.get("timestamp").and_then(CompactValue::as_str);
  let at = timestamp.map(parse_message_time).transpose()?;
  Ok(
    items
      .iter()
      .filter_map(|item| item.as_str())
      .filter(|item_id| valid_item_id(item_id))
      .map(|item_id| ClickRecord {
        item_id: item_id.to_string(),
        label: ANSWER_LABEL.to_string(),
        at,
      })
      .collect(),
  )
}

/// Record one click. A done record stays as it is, so a later click on its item changes nothing. A reply record stays
/// too under a click that closes nothing, so the item stays closed. Any other record gives way to the newest click on
/// its item.
fn record_click(records: &mut Vec<ClickRecord>, click: ClickRecord) {
  if let Some(index) = records.iter().position(|record| record.item_id == click.item_id) {
    let held = &records[index];
    if held.is_done() || (held.closes_item() && !click.closes_item()) {
      return;
    }
    records.remove(index);
  }
  records.push(click);
  if records.len() > MAX_CLICKED_WAITING_ITEMS {
    let expired = records.len() - MAX_CLICKED_WAITING_ITEMS;
    records.drain(..expired);
  }
}

/// The item clicks of a status click message for `session_id`: each item line followed by an answer line, with that
/// answer's label. A line that names the whole list or the session status, a line of another session, and an item line
/// with no answer below it name no click.
pub(crate) fn status_waiting_clicks(
  event: &ChatEvent,
  session_id: &str,
) -> StoreResult<Vec<ClickRecord>> {
  let Some(content) = event.get("content").and_then(CompactValue::as_str) else {
    return Ok(Vec::new());
  };
  let clicks = clicked_items(content, session_id);
  if clicks.is_empty() {
    return Ok(Vec::new());
  }
  let timestamp = event.get("timestamp").and_then(CompactValue::as_str);
  let at = timestamp.map(parse_message_time).transpose()?;
  Ok(
    clicks
      .into_iter()
      .map(|(item_id, label)| ClickRecord { item_id, label: label.to_string(), at })
      .collect(),
  )
}

/// The item id and the button label of each click in the status click message `content` that names an item of
/// `session_id`, in message order. Any other text names none.
pub fn clicked_items<'a>(content: &'a str, session_id: &str) -> Vec<(String, &'a str)> {
  let mut lines = content.lines();
  if lines.next() != Some(HEADER) {
    return Vec::new();
  }
  let mut clicks = Vec::new();
  // The item id of the click line just read, while its answer line is the next line.
  let mut awaiting: Option<String> = None;
  for line in lines {
    if let Some(target) = click_target(line) {
      awaiting = named_item(target, session_id);
    } else if let Some(answer) = line.trim_start().strip_prefix(ANSWER_MARK) {
      let label = answer.trim();
      if let Some(item_id) = awaiting.take().filter(|_| !label.is_empty()) {
        clicks.push((item_id, label));
      }
    } else {
      awaiting = None;
    }
  }
  clicks
}

/// The text after the `N. ▸ ` marker of a click line, or `None` when the line is not a click line.
fn click_target(line: &str) -> Option<&str> {
  let (number, target) = line.split_once(". ▸ ")?;
  number.parse::<usize>().ok().filter(|number| *number > 0)?;
  Some(target)
}

/// The item id that a click target names when it is an item of `session_id` with an id and a since time.
fn named_item(target: &str, session_id: &str) -> Option<String> {
  let reference = target.strip_prefix("Waiting on you · session ")?;
  let (owner, reference) = reference.split_once(" · item ")?;
  if owner != session_id {
    return None;
  }
  let (item_id, since) = reference.split_once(" · since ")?;
  (valid_item_id(item_id) && !since.is_empty()).then(|| item_id.to_string())
}

fn parse_message_time(value: &str) -> StoreResult<UtcDateTime> {
  UtcDateTime::parse(value)
    .map_err(|error| StoreError::new(format!("a status click's time does not parse: {error}")))
}

/// The records as the checkpoint's `clicked` array.
pub(crate) fn clicked_value(records: &[ClickRecord]) -> Value {
  Value::Array(
    records
      .iter()
      .map(|record| json!({"item_id": record.item_id, "label": record.label, "at": record.at.map(UtcDateTime::to_str)}))
      .collect(),
  )
}

/// The records of a checkpoint's `clicked` array; `None` when an entry has another shape, so the checkpoint does not
/// parse and the fact fold runs over the log.
pub(crate) fn clicked_from_value(value: &Value) -> Option<Vec<ClickRecord>> {
  value
    .as_array()?
    .iter()
    .map(|entry| {
      let item_id = entry.get("item_id")?.as_str().filter(|id| valid_item_id(id))?.to_string();
      let label = entry.get("label")?.as_str()?.to_string();
      let at = match entry.get("at")? {
        Value::Null => None,
        time => Some(UtcDateTime::parse(time.as_str()?).ok()?),
      };
      Some(ClickRecord { item_id, label, at })
    })
    .collect()
}
