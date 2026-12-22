//! The assistant text of stored rows: one row's text, and the newest answer of a run.

use charliebot_core::continued_text::{NewestText, continues_text};
use charliebot_core::event_types::{self, EventFields};
use serde_json::{Value, json};

use crate::{StoreError, StoreResult};

pub(crate) fn extract_message_field<E: EventFields>(
  blocks: &[&E],
  field: &str,
) -> StoreResult<String> {
  let mut text = String::new();
  for block in blocks {
    if block.field("type").and_then(EventFields::as_str_field) == Some(field) {
      let value = match block.field(field) {
        Some(value) => value
          .as_str_field()
          .ok_or_else(|| StoreError::new(format!("message {field} block must contain a string")))?,
        None => "",
      };
      text.push_str(value);
    }
  }
  Ok(text)
}

/// Return the newest non-empty assistant text and its source timestamp.
pub fn run_last_assistant_text<E: EventFields>(events: &[&E]) -> StoreResult<Option<Value>> {
  let answer = |(text, timestamp): (String, Value)| {
    let text = text.trim();
    (!text.is_empty()).then(|| json!({"text": text, "timestamp": timestamp}))
  };
  let mut walk = NewestText::default();
  for event in events.iter().rev() {
    let Some(text) = assistant_row_text(*event)? else { continue };
    let timestamp =
      event.field("timestamp").map(EventFields::to_owned_value).unwrap_or(Value::Null);
    if let Some(found) = walk.push_older(&text, continues_text(*event), timestamp).and_then(answer)
    {
      return Ok(Some(found));
    }
  }
  Ok(walk.into_partial().and_then(answer))
}

/// The text of one `assistant` row, or `None` when the event is no `assistant` row or holds no text.
pub(crate) fn assistant_row_text<E: EventFields>(event: &E) -> StoreResult<Option<String>> {
  if event.field("type").and_then(EventFields::as_str_field) != Some(event_types::ASSISTANT) {
    return Ok(None);
  }
  let Some(blocks) = event
    .field("message")
    .and_then(|message| message.field("content"))
    .and_then(EventFields::array_items)
  else {
    return Ok(None);
  };
  let block_refs: Vec<&E> = blocks.iter().collect();
  let text = extract_message_field(&block_refs, "text")?;
  Ok((!text.is_empty()).then_some(text))
}
