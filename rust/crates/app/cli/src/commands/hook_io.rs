//! The I/O every hook guard shares: one hook event read from stdin as JSON, the `hookSpecificOutput` envelope a
//! decision takes, and one decision written to stdout as one JSON line. A guard decides; this module reads, shapes and
//! writes. Failures come back as messages, and each command maps them to the exit class it has always used.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use charliebot_backends::drivers::claude_code::claude_launch;
use charliebot_core::event_types;
use charliebot_core::hooks::{
  HOOK_EVENT_NAME_FIELD, HOOK_SPECIFIC_OUTPUT_FIELD, PERMISSION_DECISION_FIELD,
};
use serde_json::{Map, Value, json};

/// The variable the Devin CLI sets to its project directory. Devin's hook events carry no `cwd`, so it names the directory.
const DEVIN_PROJECT_DIR_ENV: &str = "DEVIN_PROJECT_DIR";

/// Reads the whole of `input` as one hook event.
pub fn read_event(mut input: impl Read) -> Result<Value, String> {
  let mut text = String::new();
  input.read_to_string(&mut text).map_err(|error| format!("could not read hook input: {error}"))?;
  serde_json::from_str(&text).map_err(|error| format!("invalid hook JSON: {error}"))
}

/// The tool name of a hook event, or an empty name when the event carries none.
fn tool_name(event: &Value) -> &str {
  event.get(event_types::TOOL_NAME).and_then(Value::as_str).unwrap_or("")
}

/// Whether `tool` is a Devin tool, whose hook events carry no `cwd`.
fn is_devin_tool(tool: &str) -> bool {
  matches!(
    tool,
    event_types::DEVIN_SHELL_TOOL | event_types::DEVIN_WRITE_TOOL | event_types::DEVIN_EDIT_TOOL
  )
}

/// The command of a shell tool event, which Claude Code and Devin name differently. `None` for an event of another
/// tool, which a shell guard passes without a call.
pub fn bash_command(event: &Value) -> Result<Option<&str>, String> {
  if !matches!(tool_name(event), event_types::SHELL_TOOL | event_types::DEVIN_SHELL_TOOL) {
    return Ok(None);
  }
  event
    .pointer(&format!("/{}/command", event_types::TOOL_INPUT))
    .and_then(Value::as_str)
    .map(Some)
    .ok_or_else(|| {
      format!("{} hook input must include a string tool_input.command", tool_name(event))
    })
}

/// The working directory of a hook event. An event's string `cwd` names it. A Devin event without one takes
/// `DEVIN_PROJECT_DIR`, then the process directory. Any other event without one has no working directory: `None`.
pub fn event_cwd(event: &Value) -> Result<Option<String>, String> {
  event_cwd_with(event, std::env::var_os(DEVIN_PROJECT_DIR_ENV), std::env::current_dir)
}

/// The working directory of a hook event that must have one: `event_cwd`, which fails when the event has none.
pub fn required_cwd(event: &Value) -> Result<String, String> {
  required_cwd_with(event, std::env::var_os(DEVIN_PROJECT_DIR_ENV), std::env::current_dir)
}

/// `required_cwd` with its environment and process directory passed in.
fn required_cwd_with(
  event: &Value,
  project_dir: Option<OsString>,
  process_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<String, String> {
  event_cwd_with(event, project_dir, process_dir)?
    .ok_or_else(|| format!("{} hook input must include a string cwd", tool_name(event)))
}

/// `event_cwd` with its environment and process directory passed in, so the rule is tested without touching them.
fn event_cwd_with(
  event: &Value,
  project_dir: Option<OsString>,
  process_dir: impl FnOnce() -> io::Result<PathBuf>,
) -> Result<Option<String>, String> {
  match event.get("cwd") {
    None | Some(Value::Null) => {}
    Some(Value::String(cwd)) if !cwd.is_empty() => return Ok(Some(cwd.clone())),
    Some(other) => {
      return Err(format!(
        "{} hook input cwd must be a non-empty string, got {other}",
        tool_name(event)
      ));
    }
  }
  let tool = tool_name(event);
  if !is_devin_tool(tool) {
    return Ok(None);
  }
  if let Some(dir) = project_dir.filter(|dir| !dir.is_empty()) {
    return dir.into_string().map(Some).map_err(|_| {
      format!(
        "{DEVIN_PROJECT_DIR_ENV} is not valid UTF-8, so the {tool} hook has no working directory"
      )
    });
  }
  let dir = process_dir()
    .map_err(|error| format!("the process directory of the {tool} hook is unknown: {error}"))?;
  dir
    .into_os_string()
    .into_string()
    .map(Some)
    .map_err(|_| format!("the process directory of the {tool} hook is not valid UTF-8"))
}

/// `path` as the absolute path a file tool names: a relative `path` joined to `cwd` and folded, `.` dropped and `..`
/// taking one component back and never past the root. An absolute `path` is folded the same way. `None` for a `path`
/// that is relative when `cwd` is absent, so the caller refuses it.
pub fn absolute_file_path(path: &str, cwd: Option<&str>) -> Option<String> {
  let joined =
    if Path::new(path).is_absolute() { PathBuf::from(path) } else { Path::new(cwd?).join(path) };
  let mut folded = PathBuf::new();
  for component in joined.components() {
    match component {
      Component::ParentDir => {
        if matches!(folded.components().next_back(), Some(Component::Normal(_))) {
          folded.pop();
        }
      }
      Component::CurDir => {}
      component => folded.push(component.as_os_str()),
    }
  }
  Some(folded.to_string_lossy().into_owned())
}

/// The `hookSpecificOutput` answer for `event_name`, with `fields` after its event name.
pub fn hook_output(
  event_name: &str,
  fields: impl IntoIterator<Item = (&'static str, Value)>,
) -> Value {
  let mut output = Map::new();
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

/// The sentence that ends each refusal. Without it an agent reads on as if part of the refused call had run.
pub const NOTHING_RAN: &str =
  "No part of this call ran, so it wrote nothing and any file it was to create does not exist.";

/// The `PreToolUse` refusal of one tool call, for every guard.
pub fn deny_decision(reason: &str) -> Value {
  let reason = if reason.contains(NOTHING_RAN) {
    reason.to_string()
  } else if reason.ends_with('\n') {
    format!("{reason}{NOTHING_RAN}")
  } else {
    format!("{reason} {NOTHING_RAN}")
  };
  hook_output(
    claude_launch::PRE_TOOL_USE_HOOK_EVENT,
    [(PERMISSION_DECISION_FIELD, json!("deny")), ("permissionDecisionReason", json!(reason))],
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn no_process_dir() -> io::Result<PathBuf> {
    Err(io::Error::other("no process directory in this test"))
  }

  fn event(tool: &str, extra: Value) -> Value {
    let mut event = json!({"hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": {}});
    event.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    event
  }

  #[test]
  fn a_string_cwd_is_the_working_directory_whatever_the_tool() {
    let bash = event("Bash", json!({"cwd": "/repo"}));
    assert_eq!(
      event_cwd_with(&bash, Some("/project".into()), no_process_dir).unwrap(),
      Some("/repo".to_string())
    );
    let exec = event("exec", json!({"cwd": "/repo"}));
    assert_eq!(
      event_cwd_with(&exec, Some("/project".into()), no_process_dir).unwrap(),
      Some("/repo".to_string())
    );
  }

  #[test]
  fn a_cwd_that_is_empty_or_not_a_string_fails_closed() {
    for cwd in [json!(""), json!(7), json!({"path": "/repo"}), json!(["/repo"])] {
      let event = event("exec", json!({"cwd": cwd}));
      assert!(event_cwd_with(&event, None, no_process_dir).is_err(), "{event}");
    }
  }

  #[test]
  fn a_devin_event_without_cwd_takes_the_project_dir_then_the_process_dir() {
    for tool in ["exec", "write", "edit"] {
      let no_cwd = event(tool, json!({}));
      assert_eq!(
        event_cwd_with(&no_cwd, Some("/project".into()), no_process_dir).unwrap(),
        Some("/project".to_string()),
        "{tool}"
      );
      let null_cwd = event(tool, json!({"cwd": null}));
      assert_eq!(
        event_cwd_with(&null_cwd, Some("/project".into()), no_process_dir).unwrap(),
        Some("/project".to_string()),
        "{tool}"
      );
      assert_eq!(
        event_cwd_with(&no_cwd, Some(OsString::new()), || Ok(PathBuf::from("/process"))).unwrap(),
        Some("/process".to_string()),
        "an empty DEVIN_PROJECT_DIR falls through to the process directory: {tool}"
      );
    }
  }

  #[test]
  fn a_devin_event_with_no_directory_at_all_fails_closed() {
    let exec = event("exec", json!({}));
    assert!(event_cwd_with(&exec, None, no_process_dir).is_err());
  }

  #[test]
  fn a_claude_code_bash_event_without_cwd_never_falls_back() {
    let bash = event("Bash", json!({"tool_input": {"command": "ls"}}));
    let project = || Some(OsString::from("/project"));
    let cwd = event_cwd_with(&bash, project(), || Ok(PathBuf::from("/process"))).unwrap();
    assert_eq!(cwd, None, "Bash takes no fallback, even with DEVIN_PROJECT_DIR set");
    let error = required_cwd_with(&bash, project(), || Ok(PathBuf::from("/process"))).unwrap_err();
    assert_eq!(error, "Bash hook input must include a string cwd");
  }

  #[test]
  fn a_non_devin_file_event_without_cwd_has_no_directory() {
    let write = event("Write", json!({"tool_input": {"file_path": "x.txt"}}));
    assert_eq!(event_cwd_with(&write, Some("/project".into()), no_process_dir).unwrap(), None);
  }

  #[test]
  fn bash_command_reads_exec_and_bash_and_passes_other_tools() {
    let exec = event("exec", json!({"tool_input": {"command": "git status"}}));
    assert_eq!(bash_command(&exec).unwrap(), Some("git status"));
    let bash = event("Bash", json!({"tool_input": {"command": "ls"}}));
    assert_eq!(bash_command(&bash).unwrap(), Some("ls"));
    let write = event("write", json!({"tool_input": {"file_path": "x"}}));
    assert_eq!(bash_command(&write).unwrap(), None);
  }

  #[test]
  fn a_shell_event_without_a_string_command_fails_closed() {
    let exec = event("exec", json!({"tool_input": {"command": 3}}));
    assert!(bash_command(&exec).unwrap_err().contains("must include a string tool_input.command"));
  }

  #[test]
  fn each_refusal_ends_with_one_sentence_that_nothing_ran() {
    for guard_reason in ["This search has no depth limit.", "This command waits in the foreground."]
    {
      let once = deny_decision(guard_reason);
      let reason = once["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
      assert_eq!(reason, format!("{guard_reason} {NOTHING_RAN}"));
      assert_eq!(deny_decision(reason), once);
    }
    let multiline = deny_decision("first line\nsecond line\n");
    assert_eq!(
      multiline["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap(),
      format!("first line\nsecond line\n{NOTHING_RAN}")
    );
  }

  #[test]
  fn absolute_file_path_folds_dot_and_dot_dot_and_never_climbs_past_the_root() {
    assert_eq!(absolute_file_path("./a/../b.txt", Some("/work")).unwrap(), "/work/b.txt");
    assert_eq!(
      absolute_file_path("../new/file.txt", Some("/opt/tree/existing")).unwrap(),
      "/opt/tree/new/file.txt"
    );
    assert_eq!(absolute_file_path("../../../../x", Some("/")).unwrap(), "/x");
    assert_eq!(absolute_file_path("/a/./b/../c", None).unwrap(), "/a/c");
    assert_eq!(absolute_file_path("rel.txt", None), None);
  }
}
