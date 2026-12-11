//! The click marks of a Waiting on you item in a status read. An item is `answered` when its done click names its id.
//! Its latest click with another button marks it `sent`, with that button's label and the time of the click, until the
//! item's text, context or link changes and its id with them. A leaf of the status module that the status read calls.

use charliebot_store::ClickRecord;
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};

/// Set an item's `answered` mark, and its `sent` mark when its click record names another button.
pub(super) fn set_marks(item: &mut Value, clicked: &[ClickRecord]) {
  let record = item["item_id"].as_str().and_then(|id| clicked.iter().find(|record| record.item_id == id));
  item["answered"] = json!(record.is_some_and(ClickRecord::is_done));
  if let Some(record) = record.filter(|record| !record.is_done()) {
    item["sent"] = json!({"label": record.label, "at": record.at.map(UtcDateTime::to_str)});
  }
}
