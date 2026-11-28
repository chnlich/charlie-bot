//! A worker run that could run no command did no work, so its result ends failed.
//!
//! The foreground cap refuses a shell call before its command starts when the launch cannot run it under the deadline,
//! and the refusal carries `charliebot_agents::foreground::REFUSAL_MARKER`. A run whose every shell result is such a
//! refusal ran no command. A run with one shell result that is not a refusal keeps its result, and so does a run that
//! made no shell call.

use std::collections::HashSet;
use std::path::Path;

use charliebot_agents::foreground::REFUSAL_MARKER;
use charliebot_core::event_types::{IS_ERROR, MESSAGE_CONTENT_POINTER, TOOL_NAME, TOOL_RESULT, TOOL_USE, TOOL_USE_ID};
use charliebot_store::run_records::visit_events_from_end;
use serde_json::Value;

/// The tool name of a shell call in the events log, on every backend.
const SHELL_TOOL: &str = "Bash";
/// The top-level line types that carry tool calls: a Claude wrapped message, and the canonical events of the other
/// backends.
const TOOL_LINE_TYPES: [&str; 4] = ["assistant", "user", TOOL_USE, TOOL_RESULT];

/// One tool result of the run. A wrapped Claude result names its call by id; a canonical result names its tool.
struct ToolResult {
  call_id: Option<String>,
  tool_name: Option<String>,
  refused: bool,
}

/// Whether the run whose events log is at `events_path` could run no command: it holds at least one shell result, and
/// every shell result is a refusal. A run with no events log made no tool call.
pub fn ended_without_work(events_path: &Path) -> anyhow::Result<bool> {
  if !events_path.is_file() {
    return Ok(false);
  }
  let mut shell_ids = HashSet::new();
  let mut results = Vec::new();
  visit_events_from_end(events_path, &TOOL_LINE_TYPES, |event| {
    collect(&event, &mut shell_ids, &mut results);
    None::<()>
  })?;
  let shell_results: Vec<&ToolResult> = results.iter().filter(|result| is_shell_result(result, &shell_ids)).collect();
  Ok(!shell_results.is_empty() && shell_results.iter().all(|result| result.refused))
}

/// Add the shell call ids and the tool results that one event line carries.
fn collect(event: &Value, shell_ids: &mut HashSet<String>, results: &mut Vec<ToolResult>) {
  match event.get("type").and_then(Value::as_str) {
    Some("assistant" | "user") => {
      let blocks = event.pointer(MESSAGE_CONTENT_POINTER).and_then(Value::as_array).into_iter().flatten();
      for block in blocks {
        match block.get("type").and_then(Value::as_str) {
          Some("tool_use") if block.get("name").and_then(Value::as_str) == Some(SHELL_TOOL) => {
            if let Some(id) = block.get("id").and_then(Value::as_str) {
              shell_ids.insert(id.to_string());
            }
          }
          Some("tool_result") => {
            let text = content_text(block.get("content"));
            // A wrapped result carries `is_error`; a refusal is an error result that names the marker.
            let is_error = block.get(IS_ERROR).and_then(Value::as_bool) == Some(true);
            results.push(ToolResult {
              call_id: block.get(TOOL_USE_ID).and_then(Value::as_str).map(str::to_string),
              tool_name: None,
              refused: is_error && text.contains(REFUSAL_MARKER),
            });
          }
          _ => {}
        }
      }
    }
    Some(TOOL_RESULT) => {
      let text = content_text(event.get("content"));
      // A canonical result carries no error flag, so the marker alone names a refusal.
      results.push(ToolResult {
        call_id: None,
        tool_name: event.get(TOOL_NAME).and_then(Value::as_str).map(str::to_string),
        refused: text.contains(REFUSAL_MARKER),
      });
    }
    _ => {}
  }
}

/// Whether a result answers a shell call: a wrapped result by its call id, a canonical one by its tool name.
fn is_shell_result(result: &ToolResult, shell_ids: &HashSet<String>) -> bool {
  match &result.call_id {
    Some(id) => shell_ids.contains(id),
    None => result.tool_name.as_deref() == Some(SHELL_TOOL),
  }
}

/// The text of a tool result's content: a string, or the text blocks of a list.
fn content_text(content: Option<&Value>) -> String {
  match content {
    Some(Value::String(text)) => text.clone(),
    Some(Value::Array(blocks)) => {
      blocks.iter().filter_map(|block| block.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
    }
    _ => String::new(),
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use serde_json::json;

  use super::*;

  /// The events log of one run, written as one JSON line per event.
  fn ended_without_work_of(lines: &[Value]) -> bool {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(&path, text).unwrap();
    ended_without_work(&path).unwrap()
  }

  fn shell_call(id: &str) -> Value {
    json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {}}]}})
  }

  fn result(id: &str, content: &str, is_error: bool) -> Value {
    json!({"type": "user", "message": {"content": [
      {"type": "tool_result", "content": content, "is_error": is_error, "tool_use_id": id}
    ]}})
  }

  const REFUSED: &str = "Exit code 1\ncharliebot foreground refused: foreground-call: the guard unit did not start";

  #[test]
  fn a_run_whose_every_shell_call_was_refused_ended_without_work() {
    assert!(ended_without_work_of(&[
      shell_call("t1"),
      result("t1", REFUSED, true),
      shell_call("t2"),
      result("t2", REFUSED, true),
    ]));
  }

  #[test]
  fn a_run_with_one_shell_call_that_ran_keeps_its_result() {
    assert!(!ended_without_work_of(&[
      shell_call("t1"),
      result("t1", REFUSED, true),
      shell_call("t2"),
      result("t2", "done\n", false),
    ]));
  }

  #[test]
  fn a_run_with_no_shell_call_keeps_its_result() {
    let read = json!({"type": "assistant", "message": {"content": [
      {"type": "tool_use", "id": "r1", "name": "Read", "input": {}}
    ]}});
    assert!(!ended_without_work_of(&[read, result("r1", REFUSED, true)]));
  }

  #[test]
  fn a_failed_command_that_ran_is_not_a_refusal() {
    assert!(!ended_without_work_of(&[shell_call("t1"), result("t1", "Exit code 2\nno such file", true),]));
  }

  #[test]
  fn a_shell_result_without_its_call_in_the_log_is_not_counted() {
    assert!(!ended_without_work_of(&[result("t9", REFUSED, true)]));
  }

  #[test]
  fn canonical_events_of_another_backend_name_their_shell_tool() {
    let refused = json!({"type": "tool_result", "tool_name": "Bash", "content": REFUSED});
    let ran = json!({"type": "tool_result", "tool_name": "Bash", "content": "ok"});
    assert!(ended_without_work_of(std::slice::from_ref(&refused)));
    assert!(!ended_without_work_of(&[refused, ran]));
  }

  #[test]
  fn a_run_without_an_events_log_made_no_tool_call() {
    let directory = tempfile::tempdir().unwrap();
    assert!(!ended_without_work(&directory.path().join("events.jsonl")).unwrap());
  }
}
