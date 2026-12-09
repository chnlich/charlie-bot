//! The I/O every hook guard shares: one hook event read from stdin as JSON, the `hookSpecificOutput` envelope a
//! decision takes, and one decision written to stdout as one JSON line. A guard decides; this module reads, shapes and
//! writes. Failures come back as messages, and each command maps them to the exit class it has always used.

use std::io::{self, Read, Write};

use charliebot_claude_code::claude_launch;
use charliebot_core::event_types;
use charliebot_core::hooks::{HOOK_EVENT_NAME_FIELD, HOOK_SPECIFIC_OUTPUT_FIELD, PERMISSION_DECISION_FIELD};
use serde_json::{Value, json};

/// Reads the whole of `input` as one hook event.
pub fn read_event(mut input: impl Read) -> Result<Value, String> {
  let mut text = String::new();
  input.read_to_string(&mut text).map_err(|error| format!("could not read hook input: {error}"))?;
  serde_json::from_str(&text).map_err(|error| format!("invalid hook JSON: {error}"))
}

/// The command of a Bash tool event. `None` for an event of another tool, which a Bash guard passes without a call.
pub fn bash_command(event: &Value) -> Result<Option<&str>, String> {
  if event.get(event_types::TOOL_NAME).and_then(Value::as_str) != Some(event_types::SHELL_TOOL) {
    return Ok(None);
  }
  event
    .pointer(&format!("/{}/command", event_types::TOOL_INPUT))
    .and_then(Value::as_str)
    .map(Some)
    .ok_or_else(|| "Bash hook input must include a string tool_input.command".to_string())
}

/// The `hookSpecificOutput` answer for `event_name`, with `fields` after its event name.
pub fn hook_output(event_name: &str, fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
  let mut output = serde_json::Map::new();
  output.insert(HOOK_EVENT_NAME_FIELD.to_string(), json!(event_name));
  output.extend(fields.into_iter().map(|(key, value)| (key.to_string(), value)));
  json!({ (HOOK_SPECIFIC_OUTPUT_FIELD): output })
}

/// Writes `value` as one JSON line.
pub fn write_line(output: &mut impl Write, value: &Value) -> io::Result<()> {
  serde_json::to_writer(&mut *output, value).map_err(io::Error::other)?;
  output.write_all(b"\n")
}

/// Writes one decision as one JSON line, naming the hook output when the write fails.
pub fn write_decision(output: &mut impl Write, decision: &Value) -> Result<(), String> {
  write_line(output, decision).map_err(|error| format!("could not write hook output: {error}"))
}

/// Reads one event and writes the refusal `refuse` returns as a `PreToolUse` deny decision. `None` writes nothing.
pub fn run_guard(
  input: impl Read,
  output: &mut impl Write,
  refuse: impl FnOnce(&Value) -> Result<Option<String>, String>,
) -> Result<(), String> {
  let event = read_event(input)?;
  if let Some(reason) = refuse(&event)? {
    write_decision(output, &deny_decision(&reason))?;
  }
  Ok(())
}

/// Reads one event. For a Bash event, `refuse` gets the event and its command and returns the reason to refuse it, or
/// `None` to let it run. An event of another tool passes without a call.
pub fn run_bash_guard(
  input: impl Read,
  output: &mut impl Write,
  refuse: impl FnOnce(&Value, &str) -> Result<Option<&'static str>, String>,
) -> Result<(), String> {
  run_guard(input, output, |event| {
    let Some(command) = bash_command(event)? else {
      return Ok(None);
    };
    Ok(refuse(event, command)?.map(str::to_string))
  })
}

fn deny_decision(reason: &str) -> Value {
  hook_output(
    claude_launch::PRE_TOOL_USE_HOOK_EVENT,
    [(PERMISSION_DECISION_FIELD, json!("deny")), ("permissionDecisionReason", json!(reason))],
  )
}
