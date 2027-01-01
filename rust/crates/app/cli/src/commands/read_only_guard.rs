//! `charliebot read-only-guard`: the `PreToolUse` hook of a run that may only read. It denies each tool call but:
//! `Read` in a side question's fork; with `--lookups`, `Read`, a `Grep` or `Glob` whose search root stays bounded
//! (see [`roots`]), and the Bash commands that [`lookups`] passes, in the run that answers a page question.
//! Input that it cannot parse is an error, which the hook command turns into a denial.

mod lookups;
mod roots;

use std::ffi::OsString;

use std::io::{Read, Write};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::event_types;
use serde_json::Value;

use super::hook_io;

const DENY_REASON: &str = "Side question: read-only. Only the Read tool works here.";

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let lookups = match args {
    [] => false,
    [flag] if flag == "--lookups" => true,
    _ => return Err(CliExit::usage("usage: charliebot read-only-guard [--lookups]")),
  };
  run(lookups, &mut std::io::stdin().lock(), &mut std::io::stdout().lock())
}

fn run(lookups: bool, input: &mut impl Read, output: &mut impl Write) -> Result<(), CliExit> {
  let event = hook_io::read_event(input).map_err(CliExit::usage)?;
  let tool = event
    .get(event_types::TOOL_NAME)
    .and_then(Value::as_str)
    .ok_or_else(|| CliExit::usage("hook input must include a string tool_name".to_string()))?;
  if tool == event_types::READ_TOOL {
    return Ok(());
  }
  let reason = if !lookups {
    DENY_REASON.to_string()
  } else if matches!(tool, event_types::GREP_TOOL | event_types::GLOB_TOOL) {
    match roots::refusal(tool, &event, &roots::wide_dirs()).map_err(CliExit::usage)? {
      Some(reason) => format!("Lookups only: {reason}."),
      None => return Ok(()),
    }
  } else if tool == event_types::SHELL_TOOL {
    let command = event
      .get(event_types::TOOL_INPUT)
      .and_then(|input| input.get(event_types::COMMAND))
      .and_then(Value::as_str)
      .ok_or_else(|| CliExit::usage("hook input must include a string command".to_string()))?;
    match lookups::check(command) {
      Ok(()) => return Ok(()),
      Err(reason) => format!("Lookups only: {reason}."),
    }
  } else {
    "Lookups only: this tool is not one.".to_string()
  };
  let decision = hook_io::deny_decision(&reason);
  hook_io::write_decision(output, &decision).map_err(CliExit::usage)
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use serde_json::json;

  use super::*;

  /// Whether the guard answers this event with a denial, or fails (which the hook command turns into one).
  fn denies(input: &str) -> bool {
    let mut output = Vec::new();
    match run(false, &mut input.as_bytes(), &mut output) {
      Ok(()) => String::from_utf8(output).unwrap().contains("\"deny\""),
      Err(_) => true,
    }
  }

  /// Whether the lookups guard answers this event with a denial, or fails.
  fn lookups_deny(input: &str) -> bool {
    let mut output = Vec::new();
    match run(true, &mut input.as_bytes(), &mut output) {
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

  #[test]
  fn lookups_refuse_a_search_of_the_session_store_and_pass_one_session() {
    let store = charliebot_core::config::sessions_dir_in(
      &charliebot_core::home::charliebot_home_dir().expect("the test home resolves"),
    );
    let call = |path: &Path| {
      json!({
        "tool_name": "Grep",
        "tool_input": {"pattern": "needle", "path": path},
        "cwd": "/tmp",
      })
      .to_string()
    };
    assert!(lookups_deny(&call(&store)));
    let session = store.join("00000000-0000-4000-8000-000000000001/material");
    assert!(!lookups_deny(&call(&session)));
    assert!(!lookups_deny(
      &json!({
        "tool_name": "Glob",
        "tool_input": {"pattern": "**/*.rs"},
        "cwd": "/tmp",
      })
      .to_string()
    ));
  }
}
