//! The Remaining reminder, the hook's half. The read-budget hook runs this for each tool result. After a Bash call whose
//! command runs `web status set`, it asks the server for the session's reminder and adds the text to its output as
//! `additionalContext`. The server reads the cold-read record and the stored status, so the reminder does not depend on
//! what the call printed, and it rides the same output whatever that output became.

use std::path::Path;

use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::event_types::SHELL_TOOL;
use charliebot_core::hooks::{ADDITIONAL_CONTEXT_FIELD, HOOK_EVENT_NAME_FIELD, HOOK_SPECIFIC_OUTPUT_FIELD};
use charliebot_store::chat_events::{find_in_log, session_log_paths};
use charliebot_store::layout;
use charliebot_web_reply::remaining_reminder::{REMAINING_READ_FIELD, REMINDER_FIELD};
use charliebot_web_reply::route_paths::STATUS_PATH;
use serde_json::{Map, Value, json};

/// The text that makes a Bash call a reminder call.
const SET_COMMAND: &str = "web status set";

/// The reminder text for one tool call, or `None`. Only a Bash call whose command runs `web status set` in a session
/// whose event log holds a Remaining cold read asks the server; the server applies the turn's conditions.
pub fn reminder_for_tool(
  run_dir: &Path,
  tool_name: &str,
  tool_input: &Map<String, Value>,
) -> Result<Option<String>, CliExit> {
  if !runs_status_set(tool_name, tool_input) {
    return Ok(None);
  }
  let session_dir = session_dir_of(run_dir)?;
  if !log_holds_remaining_read(session_dir)? {
    return Ok(None);
  }
  let session_id = session_dir
    .file_name()
    .and_then(|name| name.to_str())
    .map(str::to_string)
    .ok_or_else(|| CliExit::usage(format!("session directory {} has no UTF-8 name", session_dir.display())))?;
  let query = vec![("session_id".to_string(), session_id), (REMINDER_FIELD.to_string(), "1".to_string())];
  let answer = client::get(STATUS_PATH, Some(query))?;
  match answer.get(REMINDER_FIELD) {
    Some(Value::String(text)) => Ok(Some(text.clone())),
    Some(Value::Null) => Ok(None),
    _ => Err(CliExit::usage(format!("the status answer must carry {REMINDER_FIELD} as a string or null"))),
  }
}

/// Whether the call is a Bash call whose command runs `web status set`.
fn runs_status_set(tool_name: &str, tool_input: &Map<String, Value>) -> bool {
  tool_name == SHELL_TOOL && tool_input.get("command").and_then(Value::as_str).is_some_and(|c| c.contains(SET_COMMAND))
}

/// The session directory that holds `run_dir`.
fn session_dir_of(run_dir: &Path) -> Result<&Path, CliExit> {
  layout::session_dir_of_run(run_dir)
    .ok_or_else(|| CliExit::usage(format!("run directory {} is not inside a session", run_dir.display())))
}

/// Whether one of the session's chat event logs holds a Remaining cold-read record. Only that record carries the digest
/// field [`REMAINING_READ_FIELD`] names at the top of its event, so a session without one has no reminder to ask the
/// server for.
fn log_holds_remaining_read(session_dir: &Path) -> Result<bool, CliExit> {
  let paths = session_log_paths(session_dir)
    .map_err(|error| CliExit::usage(format!("could not list the event logs of {}: {error}", session_dir.display())))?;
  for path in paths {
    let found = find_in_log(&path, |event| event.get(REMAINING_READ_FIELD).map(|_| ()))
      .map_err(|error| CliExit::usage(format!("could not read {}: {error}", path.display())))?;
    if found.is_some() {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The hook output with the reminder added as `additionalContext`. A notice already in the output keeps its text, and
/// the reminder follows it after a blank line. With no decision, the reminder alone is the output.
pub fn with_reminder(decision: Option<Value>, reminder: Option<String>, hook_event: &str) -> Option<Value> {
  let Some(reminder) = reminder else {
    return decision;
  };
  let mut decision =
    decision.unwrap_or_else(|| json!({(HOOK_SPECIFIC_OUTPUT_FIELD): {(HOOK_EVENT_NAME_FIELD): hook_event}}));
  let output = decision
    .get_mut(HOOK_SPECIFIC_OUTPUT_FIELD)
    .and_then(Value::as_object_mut)
    .expect("a read-budget decision carries a hookSpecificOutput object");
  let context = match output.get(ADDITIONAL_CONTEXT_FIELD).and_then(Value::as_str) {
    Some(notice) => format!("{notice}\n\n{reminder}"),
    None => reminder,
  };
  output.insert(ADDITIONAL_CONTEXT_FIELD.to_string(), json!(context));
  Some(decision)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn bash(command: &str) -> Map<String, Value> {
    Map::from_iter([("command".to_string(), json!(command))])
  }

  #[test]
  fn only_a_bash_call_that_runs_web_status_set_asks_the_server() {
    assert!(runs_status_set(SHELL_TOOL, &bash("charliebot web status set --file s.json >/dev/null; echo $?")));
    assert!(!runs_status_set(SHELL_TOOL, &bash("charliebot web status show")));
    assert!(!runs_status_set("Read", &bash("charliebot web status set")));
  }

  #[test]
  fn the_reminder_alone_is_the_output_when_no_decision_applies() {
    let output = with_reminder(None, Some("reminder".to_string()), "PostToolUseFailure").unwrap();
    assert_eq!(
      output,
      json!({"hookSpecificOutput": {"hookEventName": "PostToolUseFailure", "additionalContext": "reminder"}})
    );
  }

  #[test]
  fn the_reminder_rides_a_withheld_output_beside_its_updated_tool_output() {
    let withheld =
      json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "updatedToolOutput": {"stdout": "x"}}});
    let output = with_reminder(Some(withheld), Some("reminder".to_string()), "PostToolUse").unwrap();
    assert_eq!(output["hookSpecificOutput"]["updatedToolOutput"], json!({"stdout": "x"}));
    assert_eq!(output["hookSpecificOutput"]["additionalContext"], json!("reminder"));
  }

  #[test]
  fn the_reminder_follows_a_notice_after_a_blank_line() {
    let notice = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": "notice"}});
    let output = with_reminder(Some(notice), Some("reminder".to_string()), "PostToolUse").unwrap();
    assert_eq!(output["hookSpecificOutput"]["additionalContext"], json!("notice\n\nreminder"));
  }

  #[test]
  fn no_reminder_leaves_the_decision_as_it_was() {
    let notice = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": "notice"}});
    assert_eq!(with_reminder(Some(notice.clone()), None, "PostToolUse"), Some(notice));
    assert_eq!(with_reminder(None, None, "PostToolUse"), None);
  }

  #[test]
  fn a_log_without_a_remaining_read_field_asks_no_server() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("session");
    let data = session_dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    assert!(!log_holds_remaining_read(&session_dir).unwrap(), "a session with no event log");

    let log = layout::chat_events_path(&session_dir);
    std::fs::write(&log, "{\"type\":\"user\",\"content\":\"hi\"}\n{\"type\":\"web_status\"}\n").unwrap();
    assert!(!log_holds_remaining_read(&session_dir).unwrap(), "a log with no Remaining read");

    let line = format!("{{\"type\":\"cold_read_check\",\"name\":\"remaining\",\"{REMAINING_READ_FIELD}\":\"d\"}}");
    std::fs::write(&log, format!("{line}\n")).unwrap();
    assert!(log_holds_remaining_read(&session_dir).unwrap(), "a log with a Remaining read");
  }
}
