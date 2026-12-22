//! The Waiting on you block of a Remaining read: the session's Waiting on you items, each as its `text` and `context`,
//! under the label `Waiting on you:`. The Remaining probe input carries it after the Remaining lists, so the reader
//! judges an item against what the user is already asked to do. An empty list renders as `Waiting on you: []`, so the
//! reader sees that none is listed.

use charliebot_core::text_repr;
use serde_json::{Value, json};

use crate::cold_read_format::ITEM_JSON;

/// The Waiting on you block for `items`, a JSON list of waiting items in their stored or set-file form. A legacy item
/// stored before a context was required has none, and its entry says so with null.
pub(crate) fn render(items: &Value) -> String {
  let pairs: Vec<Value> = items
    .as_array()
    .expect("the Waiting on you items are a JSON list")
    .iter()
    .map(|item| {
      let text = item.get("text").expect("a Waiting on you item has its text");
      json!({"text": text, "context": item.get("context").cloned().unwrap_or(Value::Null)})
    })
    .collect();
  format!("Waiting on you: {}", text_repr::json_dumps(&Value::Array(pairs), &ITEM_JSON))
}

#[cfg(test)]
mod tests {
  use super::render;

  #[test]
  fn the_block_lists_each_items_text_and_context_without_its_other_fields() {
    let block =
      render(&serde_json::json!([{"text": "Decide", "context": "The line waits.", "link": "x"}]));
    assert!(block.starts_with("Waiting on you: [\n  {"), "{block}");
    assert!(
      block.contains("\"text\": \"Decide\"") && block.contains("\"context\": \"The line waits.\""),
      "{block}"
    );
    assert!(!block.contains("\"link\""), "{block}");
  }

  #[test]
  fn a_legacy_item_without_a_context_shows_a_null_context() {
    let block = render(&serde_json::json!([{"text": "Legacy"}]));
    assert!(block.contains("\"context\": null"), "{block}");
  }

  #[test]
  fn an_empty_list_renders_an_explicit_empty_block() {
    assert_eq!(render(&serde_json::json!([])), "Waiting on you: []");
  }
}
