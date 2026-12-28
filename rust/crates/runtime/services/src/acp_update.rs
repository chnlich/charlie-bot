//! The kind of one ACP `session/update` notification. The codec in `charliebot-agents`, the Devin dialect in
//! `charliebot-backends` and the inference counter `acp_usage` read it through this module: the counter lives in this
//! crate, and the other two depend on it.

use serde_json::Value;

/// The kind of an update that reports one inference's token counts.
pub const USAGE_UPDATE: &str = "usage_update";

/// The kind of an update that announces a tool call.
pub const TOOL_CALL: &str = "tool_call";

/// The kind of an update that reports a tool call's progress or end.
pub const TOOL_CALL_UPDATE: &str = "tool_call_update";

/// The kind that the `update` object of a notification names, or `None` when it names none.
pub fn update_kind(update: &Value) -> Option<&str> {
  update.get("sessionUpdate").and_then(Value::as_str)
}
