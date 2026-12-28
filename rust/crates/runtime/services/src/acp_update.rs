//! The kind of one ACP `session/update` notification. The codec in `charliebot-agents`, the Devin dialect in
//! `charliebot-backends` and the inference counter here read it through this module: this crate is the lowest one
//! that all three reach.

use serde_json::Value;

/// The kind of an update that reports one inference's token counts.
pub const USAGE_UPDATE: &str = "usage_update";

/// The kind that the `update` object of a notification names, or `None` when it names none.
pub fn update_kind(update: &Value) -> Option<&str> {
  update.get("sessionUpdate").and_then(Value::as_str)
}
