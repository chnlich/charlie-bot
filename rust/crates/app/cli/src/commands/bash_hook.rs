//! Shared `PreToolUse` hook I/O: one event on stdin and a deny decision on stdout when a guard refuses it.
//! Bash guards use `run_bash_guard`; guards that also inspect file tools use `run_guard`.

use std::io::{Read, Write};

use charliebot_claude_code::claude_launch;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::event_types;
use charliebot_core::hooks::{HOOK_EVENT_NAME_FIELD, HOOK_SPECIFIC_OUTPUT_FIELD, PERMISSION_DECISION_FIELD};
use serde_json::{Value, json};

/// Reads one hook event from `input`. An event for another tool passes without a call. For a Bash event, `refuse` gets
/// the event and its command, and returns the reason to refuse it, or `None` to let it run. A refusal writes the deny
/// decision that carries the reason.
pub fn run_bash_guard<R: Read, W: Write>(
  input: R,
  output: &mut W,
  refuse: impl FnOnce(&Value, &str) -> Result<Option<&'static str>, String>,
) -> Result<(), CliExit> {
  run_guard(input, output, |event| {
    if event.get(event_types::TOOL_NAME).and_then(Value::as_str) != Some(event_types::SHELL_TOOL) {
      return Ok(None);
    }
    let command = event
      .pointer(&format!("/{}/command", event_types::TOOL_INPUT))
      .and_then(Value::as_str)
      .ok_or_else(|| "Bash hook input must include a string tool_input.command".to_string())?;
    Ok(refuse(event, command)?.map(str::to_string))
  })
}

/// Reads one hook event and writes the refusal returned by `refuse` as a deny decision.
pub fn run_guard<R: Read, W: Write>(
  mut input: R,
  output: &mut W,
  refuse: impl FnOnce(&Value) -> Result<Option<String>, String>,
) -> Result<(), CliExit> {
  let mut input_text = String::new();
  input
    .read_to_string(&mut input_text)
    .map_err(|error| CliExit::error(format!("could not read hook input: {error}")))?;
  let event: Value =
    serde_json::from_str(&input_text).map_err(|error| CliExit::error(format!("invalid hook JSON: {error}")))?;
  if let Some(reason) = refuse(&event).map_err(CliExit::error)? {
    serde_json::to_writer(&mut *output, &deny_decision(&reason))
      .map_err(|error| CliExit::error(format!("could not write hook output: {error}")))?;
    output.write_all(b"\n").map_err(|error| CliExit::error(format!("could not write hook output: {error}")))?;
  }
  Ok(())
}

fn deny_decision(reason: &str) -> Value {
  json!({
    (HOOK_SPECIFIC_OUTPUT_FIELD): {
      (HOOK_EVENT_NAME_FIELD): claude_launch::PRE_TOOL_USE_HOOK_EVENT,
      (PERMISSION_DECISION_FIELD): "deny",
      "permissionDecisionReason": reason
    }
  })
}
