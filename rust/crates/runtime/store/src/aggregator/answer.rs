//! The mark of the message that ends an answer. One turn can hold several answers, each closed by its own `result`
//! event, so the assistant message holding an answer's last text carries the result's text as `answer`.

use charliebot_core::event_types::{self, EventFields};
use serde_json::{Value, json};

use super::{MessageAggregator, parent_tool_use_id};
use crate::StoreResult;

fn mark(message: &mut Value, answer: &str) {
  if let Some(object) = message.as_object_mut() {
    object.insert(event_types::ANSWER.to_string(), json!(answer));
  }
}

impl MessageAggregator {
  /// Marks the draft being committed when a `result` closed an answer on it. A mark is set only while the draft
  /// holds text, so the commit that follows takes it.
  pub(super) fn mark_draft_answer(&mut self, message: &mut Value) {
    if let Some(answer) = self.answer_mark.take() {
      mark(message, &answer);
    }
  }

  /// A `result` event ends one answer of the run: its text is the last assistant text of that answer. The open
  /// draft holds that text until the next commit, which marks the message; a text committed already gets the mark
  /// through a `message_update`. A subagent's own result and a result without text mark nothing.
  pub(super) fn feed_result<E: EventFields>(&mut self, event: &E) -> StoreResult<Vec<Value>> {
    if parent_tool_use_id(event)?.is_some() {
      return Ok(Vec::new());
    }
    let Some(text) = event.field("result").and_then(EventFields::as_str_field) else {
      return Ok(Vec::new());
    };
    if text.is_empty() {
      return Ok(Vec::new());
    }
    if !self.assistant_buf.is_empty() {
      self.answer_mark = Some(text.to_string());
      return Ok(Vec::new());
    }
    let Some(message) = self.text_message.as_mut() else { return Ok(Vec::new()) };
    if message.get(event_types::ANSWER).is_some() {
      return Ok(Vec::new());
    }
    mark(message, text);
    Ok(vec![json!({"type": "message_update", "message": message.clone()})])
  }
}
