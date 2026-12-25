//! `charliebot read-only-guard`: the `PreToolUse` hook of a side question's fork. It lets `Read` through and denies
//! every other tool. Input that it cannot parse is an error, which the hook command turns into a denial.

use std::io::{Read, Write};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::event_types;
use charliebot_core::hooks::{PERMISSION_DECISION_FIELD, PRE_TOOL_USE_HOOK_EVENT};
use serde_json::{Value, json};

use super::hook_io;

const DENY_REASON: &str = "Side question: read-only. Only the Read tool works here.";

pub fn main() -> Result<(), CliExit> {
  run(&mut std::io::stdin().lock(), &mut std::io::stdout().lock())
}

fn run(input: &mut impl Read, output: &mut impl Write) -> Result<(), CliExit> {
  let event = hook_io::read_event(input).map_err(CliExit::usage)?;
  let tool = event
    .get(event_types::TOOL_NAME)
    .and_then(Value::as_str)
    .ok_or_else(|| CliExit::usage("hook input must include a string tool_name".to_string()))?;
  if tool == event_types::READ_TOOL {
    return Ok(());
  }
  let decision = hook_io::hook_output(
    PRE_TOOL_USE_HOOK_EVENT,
    [(PERMISSION_DECISION_FIELD, json!("deny")), ("permissionDecisionReason", json!(DENY_REASON))],
  );
  hook_io::write_decision(output, &decision).map_err(CliExit::usage)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Whether the guard answers this event with a denial, or fails (which the hook command turns into one).
  fn denies(input: &str) -> bool {
    let mut output = Vec::new();
    match run(&mut input.as_bytes(), &mut output) {
      Ok(()) => String::from_utf8(output).unwrap().contains("\"deny\""),
      Err(_) => true,
    }
  }

  #[test]
  fn only_read_passes() {
    for tool in ["Bash", "Write", "Edit", "Agent", "mcp__server__write", "read"] {
      assert!(denies(&json!({"tool_name": tool}).to_string()), "{tool}");
    }
    for malformed in ["", "not json", "{}", "{\"tool_name\": 1}"] {
      assert!(denies(malformed), "{malformed}");
    }
    assert!(!denies(&json!({"tool_name": "Read"}).to_string()));
  }
}
