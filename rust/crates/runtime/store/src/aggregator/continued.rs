//! A row that continues the text of the row before it. While that text is still the open draft, `feed_assistant`
//! appends to it. A user message or a system line that lands between the two rows has committed it already, and then
//! the row joins the committed message, which goes out again under its id.

use charliebot_core::continued_text::continues_text;
use charliebot_core::event_types::EventFields;
use serde_json::{Value, json};

use super::MessageAggregator;
use crate::StoreResult;
use crate::run_text::assistant_row_text;

impl MessageAggregator {
  /// Keep a committed message that holds assistant text, for a continued row to join.
  pub(super) fn remember_text_message(&mut self, message: &Value) {
    if !self.assistant_buf.is_empty() {
      self.text_message = Some(message.clone());
    }
  }

  /// The `message_update` frame of a continued row whose first half is committed. `None` sends the row to the draft:
  /// an unmarked row, a row whose first half the draft holds, or a row whose first half this feed never read, such as
  /// in a history slice that starts between the two.
  pub(super) fn join_committed_text<E: EventFields>(
    &mut self,
    event: &E,
  ) -> StoreResult<Option<Vec<Value>>> {
    if !self.assistant_buf.is_empty() || !continues_text(event) {
      return Ok(None);
    }
    let (Some(message), Some(text)) = (self.text_message.as_mut(), assistant_row_text(event)?)
    else {
      return Ok(None);
    };
    let mut content = message["content"].as_str().unwrap_or_default().to_string();
    content.push_str(&text);
    message["content"] = json!(content);
    Ok(Some(vec![json!({"type": "message_update", "message": message.clone()})]))
  }
}
