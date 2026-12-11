//! The status clicks of a user message. Each click names one Waiting on you item by its id and carries the button it
//! pressed: the first `↳` line directly below the click's `▸` line. The task fold keeps one click record per item, and
//! an append reads the same lines to mark the session's sidebar row for a fresh probe.

use serde_json::{Value, json};

use crate::compact::CompactValue;
use crate::event_types::ChatEvent;
use crate::metadata::UtcDateTime;
use crate::waiting_item_id::valid_item_id;
use crate::{StoreError, StoreResult};

/// The label of the done click. Only this click marks its item done; any other label marks the item as sent.
const DONE_LABEL: &str = "Done";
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
  /// Whether the click is a done click, the one that marks its item done.
  pub fn is_done(&self) -> bool {
    self.label == DONE_LABEL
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
  Ok(())
}

/// Record one click. A done record stays as it is, so a later click on its item changes nothing. Any other record
/// gives way to the newest click on its item, and a done click replaces it.
fn record_click(records: &mut Vec<ClickRecord>, click: ClickRecord) {
  if let Some(index) = records.iter().position(|record| record.item_id == click.item_id) {
    if records[index].is_done() {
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
pub(crate) fn status_waiting_clicks(event: &ChatEvent, session_id: &str) -> StoreResult<Vec<ClickRecord>> {
  let Some(content) = event.get("content").and_then(CompactValue::as_str) else {
    return Ok(Vec::new());
  };
  let mut lines = content.lines();
  if lines.next() != Some(HEADER) {
    return Ok(Vec::new());
  }
  let timestamp = event.get("timestamp").and_then(CompactValue::as_str);
  let mut clicks = Vec::new();
  // The item id of the click line just read, while its answer line is the next line.
  let mut awaiting: Option<String> = None;
  for line in lines {
    if let Some(target) = click_target(line) {
      awaiting = named_item(target, session_id);
    } else if let Some(answer) = line.trim_start().strip_prefix(ANSWER_MARK) {
      let label = answer.trim();
      if let Some(item_id) = awaiting.take().filter(|_| !label.is_empty()) {
        let at = timestamp.map(parse_message_time).transpose()?;
        clicks.push(ClickRecord { item_id, label: label.to_string(), at });
      }
    } else {
      awaiting = None;
    }
  }
  Ok(clicks)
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
  UtcDateTime::parse(value).map_err(|error| StoreError::new(format!("a status click's time does not parse: {error}")))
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
