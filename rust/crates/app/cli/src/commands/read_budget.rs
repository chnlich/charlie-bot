//! The read-budget hook for manager turns: it withholds a successful Bash or Read output over the per-output limit,
//! `OUTPUT_LIMIT_CHARS` characters (Direct Work, `prompts/master.md`).
//!
//! `charliebot read-budget --session SID --run RUN` is the Claude Code hook that the manager turn's
//! settings register under PostToolUse (matcher *) and PostToolUseFailure (matcher *). Each event reads one
//! tool result. A successful Bash or Read result that puts more than `OUTPUT_LIMIT_CHARS` characters in front of the
//! model is withheld wherever it falls in the turn: `updatedToolOutput` replaces the text the model reads with the
//! withhold notice (`output_limit.rs`). The call already ran, so the notice names how to reach the content. Every
//! other result passes whole with no notice: a result within the limit, a failure, and a tool other than Bash or
//! Read. Exempt material — whole reads of rule and skill files, child conclusions and session status, approval
//! objects, the user's decisions, and the outcome of a CharlieBot write command whose call has no other material — is
//! never withheld, at any size, unless a glob or a `$` word names its decision path: the hook cannot resolve that
//! word, so the read is judged as ordinary material. A write's outcome stays exempt whatever its arguments name. A
//! Bash call's `cd`, a command whose output is discarded to `/dev/null` or a file, and a stdin-only filter of an
//! exempt read's output bring no material (`material.rs`). A Bash command is judged as the agent wrote it: the
//! foreground cap rewrites it into a call line before this hook reads it, and `foreground_call::judged_input` decodes
//! that line first.
//! A manager turn registers no `secret-mask` hook: this hook masks first and judges the masked output.
//!
//! The session's own rule files are the markdown files its `CLAUDE.md` names in backticks and the
//! rule files those files name in backticks, transitively. A partial read of one of them is not exempt.
//!
//! Persisted output: when a Bash output exceeds the inline limit, the model reads only the
//! `<persisted-output>` wrapper with a first-2KB preview, and the full text is saved at the
//! response's `persistedOutputPath` (`tool-results/<id>.txt` beside the transcript). The hook
//! measures the wrapper and the preview for the persisted call, and records the path with the source
//! call's exemption class. That recorded path is the link from a read-back to its source: when a
//! later Read names a recorded `persistedOutputPath`, the read-back keeps the exemption of the item
//! the source call read (a Bash text extract of an approval page stays exempt), and a read-back of
//! a non-exempt source is its own read, withheld when it is over the limit. A Bash command that
//! reads the saved file is judged through the normal Bash rules. A SessionStart event, which a turn
//! started before the hook dropped its compaction reset still registers, passes nothing. A missing or malformed
//! field, a missing run directory and a state-file failure exit 2 with the error on stderr, which Claude
//! Code shows to the model.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::OnceLock;

use charliebot_backends::drivers::claude_code::claude_launch;
use charliebot_cli_common::args::with_infer_long_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::config;
use charliebot_core::event_types::{self, READ_TOOL, SHELL_TOOL, SKILL_TOOL, TOOL_INPUT_FILE_PATH};
use charliebot_core::fsutil::{self, ExclusiveLock};
use charliebot_core::home;
use charliebot_core::paths;
use charliebot_core::posix_path;
use charliebot_core::secret_mask::SecretMask;
use charliebot_core::subagent::SUBAGENT_TOOL_NAMES;
use charliebot_store::layout;
use charliebot_store::run_records::{RAW_LOG_NAME, RUN_EVENTS_NAME};
use clap::{CommandFactory, FromArgMatches, Parser};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

mod foreground_call;
use foreground_call::judged_input;
mod material;
mod mixed_write;
mod output_limit;
use super::hook_io;
use super::remaining_reminder;
use super::secret_mask;
use output_limit::{OUTPUT_LIMIT_CHARS, withhold_notice};

/// The state file under the run directory, and the lock that serializes its read-modify-write.
const STATE_FILE_NAME: &str = "read_budget.json";
const LOCK_FILE_NAME: &str = "read_budget.lock";

/// The tools whose successful output Claude Code replaces through `updatedToolOutput` (tested on
/// Claude Code 2.1.319). Only these tools' outputs are withheld; any other tool's output passes whole.
const WITHHOLDABLE_TOOLS: [&str; 2] = [SHELL_TOOL, READ_TOOL];

/// Claude Code's persisted-output preview holds at most this many characters of the output ("first
/// 2KB"), cut back to the last line end when that line end lies past the preview's halfway mark.
const PERSISTED_PREVIEW_CHARS: usize = 2000;

/// The paths of rule and skill material, whose whole reads Direct Work keeps outside the per-output limit.
const RULE_PATH: &str =
  r"(/skills/|(^|[\s:/])prompts/|SKILL\.md|LESSONS\.md|CLAUDE\.md|AGENTS\.md|\.claude/rules/)";

/// The file that states a session's effective rules, in its session directory. The markdown files it
/// names in backticks, and the files they name in turn, are the session's own rule files.
const SESSION_RULES_FILE_NAME: &str = charliebot_services::backend::CLAUDE_INSTRUCTIONS_FILE_NAME;

/// A backticked markdown path, whose capture is the path.
const BACKTICKED_MD: &str = r"`([^`\s]+\.md)`";

/// The Read input fields that make a read partial: it starts at `offset` or stops at `limit`.
const PARTIAL_READ_FIELDS: [&str; 2] = ["offset", "limit"];

/// The approval objects under a session's artifacts directory.
const APPROVAL_PATH: &str = r"/artifacts/(plan|understanding)_[^/\s]*\.html";

/// A child's conclusion: a run directory's report or findings file.
const CHILD_REPORT: &str = r"/data/runs/[^/\s]+/(report|findings)\.md";

/// CharlieBot's own coordination verbs: session status and tree, web status, child and wake records, delegation and
/// trigger receipts, plans, decisions (taste, memory), page checks. The `session` verb counts every subcommand but
/// `dialog` and `conclusion`, which read another session's record. The integration verbs read outside material, so
/// they count.
const COORDINATION_VERBS: [&str; 8] =
  ["artifact", "delegate", "improve", "memory", "plan", "publish", "taste", "web"];
const SESSION_VERB: &str = "session";
const SESSION_DIALOG: &str = "dialog";
const SESSION_CONCLUSION: &str = "conclusion";

/// The CharlieBot verbs whose call writes its record and prints that write's own outcome. A call of one of them, as
/// the only command of its Bash call that brings material, passes unwithheld. A `--help` call is not a
/// write: it prints static help. `artifact wrap` prints a whole page and `artifact check` prints a page check's report,
/// so neither is listed. The `plan` verbs print plan records, which this list does not measure, so they keep the
/// coordination class.
const WRITE_VERBS: &[&[&str]] = &[
  &["web", "reply"],
  &["web", "status", "set"],
  &["web", "status", "confirm"],
  &["session", "send"],
  &["session", "trigger"],
  &["session", "create"],
  &["session", "retry"],
  &["session", "archive"],
  &["session", "acknowledge"],
  &["session", "cancel"],
  &["session", "reparent"],
  &["session", "set-approver"],
  &["session", "set-brief"],
  &["delegate"],
  &["taste", "add"],
  &["taste", "mark"],
  &["memory", "add"],
  &["publish"],
  &["improve", "start"],
  &["improve", "stop"],
];

/// The shell readers whose presence in a Bash command keeps a rule-path read subject to the limit: their output
/// is a selection of the material, not the material itself.
const SHELL_READERS: &str = r"\bgrep\b|\brg\b|\bfind\b|\bdiff\b|git (log|diff)";

/// The decision-path names a glob or a `$` word can hide: a plan or understanding page, a report or findings
/// file, and a rule or skill file by name (`SKILL.md`, `LESSONS.md`, `CLAUDE.md`, `AGENTS.md`, `prompts/`,
/// `.claude/rules/`).
const DECISION_NAME: &str = concat!(
  r#"(plan|understanding)_[^\s/'"]*\.html|(report|findings)\.md|"#,
  r#"SKILL\.md|LESSONS\.md|CLAUDE\.md|AGENTS\.md|prompts/|\.claude/rules/"#,
);

#[derive(Parser)]
#[command(
  name = "read-budget",
  about = "Withhold a manager turn's Bash or Read output over the per-output limit"
)]
struct ReadBudgetCli {
  /// CharlieBot session id
  #[arg(long)]
  session: String,
  /// CharlieBot run id of this manager turn
  #[arg(long)]
  run: String,
  /// This run's Claude process carries the Agent tool
  #[arg(long)]
  agent_tool: bool,
  /// The delegation gate check_task_authorization passes for this session
  #[arg(long)]
  can_delegate: bool,
}

/// The run's state. `withheld` records each withheld output; `persisted` records each persisted Bash output's saved path
/// with the source call's exemption class, which links a later read-back of that path to its source.
#[derive(Serialize, Deserialize, Default, PartialEq)]
struct BudgetState {
  withheld: Vec<WithheldOutput>,
  persisted: Vec<PersistedOutput>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct WithheldOutput {
  tool_use_id: String,
  tool_name: String,
  chars: usize,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct PersistedOutput {
  path: String,
  /// The Direct Work item the source call read, `None` when its output is not exempt.
  exempt: Option<String>,
}

/// Parse the arguments and run one hook event. Parser errors print and exit on their own: help
/// exits 0, a usage error exits 2.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let command = with_infer_long_args(ReadBudgetCli::command());
  let argv = std::iter::once(OsString::from("charliebot read-budget")).chain(args.iter().cloned());
  let matches = match command.try_get_matches_from(argv) {
    Ok(matches) => matches,
    Err(error) => error.exit(),
  };
  let cli = ReadBudgetCli::from_arg_matches(&matches)
    .expect("try_get_matches_from validated the arguments");
  let home = home::charliebot_home_dir()
    .map_err(|error| CliExit::usage(format!("could not resolve the CharlieBot home: {error}")))?;
  let run_dir = layout::runs_dir(&config::sessions_dir_in(&home).join(&cli.session)).join(&cli.run);
  let mut output = std::io::stdout().lock();
  let mask = secret_mask::load_or_report("read-budget", &home);
  run(&mut std::io::stdin().lock(), &run_dir, cli.agent_tool, cli.can_delegate, &mask, &mut output)
}

fn run<R: Read, W: Write>(
  input: &mut R,
  run_dir: &Path,
  agent_tool: bool,
  can_delegate: bool,
  mask: &SecretMask,
  output: &mut W,
) -> Result<(), CliExit> {
  let mut event = hook_io::read_event(&mut *input).map_err(CliExit::usage)?;
  if !run_dir.is_dir() {
    return Err(CliExit::usage(format!("run directory {} does not exist", run_dir.display())));
  }
  let masked = secret_mask::mask_tool_response(mask, &mut event)?;
  let decision = match event_name(&event)? {
    claude_launch::POST_TOOL_USE_HOOK_EVENT | claude_launch::POST_TOOL_USE_FAILURE_HOOK_EVENT => {
      tool_result(&event, run_dir, agent_tool, can_delegate)?
    }
    // The settings register only the two tool-result events above; a SessionStart from a turn started before the
    // compaction reset was dropped, and any other event, reads nothing.
    _ => None,
  };
  let decision = secret_mask::carry_masked(decision, masked, &event);
  if let Some(decision) = decision {
    hook_io::write_decision(output, &decision).map_err(CliExit::usage)?;
  }
  Ok(())
}

/// The hook event's name, which every event carries.
fn event_name(event: &Value) -> Result<&str, CliExit> {
  event
    .get("hook_event_name")
    .and_then(Value::as_str)
    .ok_or_else(|| CliExit::usage("hook input must include a string hook_event_name"))
}

/// One tool result: decide whether the model reads it whole or the hook withholds it.
fn tool_result(
  event: &Value,
  run_dir: &Path,
  agent_tool: bool,
  can_delegate: bool,
) -> Result<Option<Value>, CliExit> {
  let hook_event = event_name(event)?;
  let failure = hook_event == claude_launch::POST_TOOL_USE_FAILURE_HOOK_EVENT;
  let tool_name = event.get(event_types::TOOL_NAME).and_then(Value::as_str).ok_or_else(|| {
    CliExit::usage(format!("{hook_event} hook input must include a string tool_name"))
  })?;
  let tool_input =
    event.get(event_types::TOOL_INPUT).and_then(Value::as_object).ok_or_else(|| {
      CliExit::usage(format!("{hook_event} hook input must include an object tool_input"))
    })?;
  let tool_use_id =
    event.get(event_types::TOOL_USE_ID).and_then(Value::as_str).ok_or_else(|| {
      CliExit::usage(format!("{hook_event} hook input must include a string tool_use_id"))
    })?;
  let cwd = event.get("cwd").and_then(Value::as_str);
  let judged = judged_input(tool_name, tool_input)?;
  let reminder = remaining_reminder::reminder_for_tool(run_dir, tool_name, &judged)?;
  let session_rules = session_rule_files(run_dir)?;
  let response = if failure {
    let error = event
      .get("error")
      .and_then(Value::as_str)
      .ok_or_else(|| CliExit::usage("PostToolUseFailure hook input must include a string error"))?;
    &string_response(error)
  } else {
    event.get("tool_response").and_then(Value::as_object).ok_or_else(|| {
      CliExit::usage("PostToolUse hook input must include an object tool_response")
    })?
  };

  let command = judged.get("command").and_then(Value::as_str);
  let mixed_write = mixed_write::is_mixed_write(!failure, tool_name, command, |command| {
    charlie_calls(command) == CharlieCalls::MixedWrite
  });

  let mut decision = None;
  let mut mixed_withheld = None;
  update_state(run_dir, |state| {
    let persisted_path = persisted_output_path(tool_name, response);
    if let Some(path) = &persisted_path {
      state.persisted.push(PersistedOutput {
        path: path.clone(),
        exempt: exempt_class(tool_name, &judged, cwd, &session_rules),
      });
    }
    let exempt = read_back_exemption(tool_name, &judged, state)
      .unwrap_or_else(|| exempt_class(tool_name, &judged, cwd, &session_rules));
    // A failure, a tool other than Bash or Read, and an output within the limit pass whole.
    if exempt.is_some() || failure || !WITHHOLDABLE_TOOLS.contains(&tool_name) {
      return;
    }
    let size = result_chars(tool_name, response);
    if size <= OUTPUT_LIMIT_CHARS {
      return;
    }
    state.withheld.push(WithheldOutput {
      tool_use_id: tool_use_id.to_string(),
      tool_name: tool_name.to_string(),
      chars: size,
    });
    if mixed_write {
      mixed_withheld = Some(mixed_write::withheld_failure(lead_handoff(agent_tool, can_delegate)));
    } else {
      let notice = withhold_notice(size, agent_tool, can_delegate);
      decision = Some(withhold_decision(tool_name, response, &notice));
    }
  })?;
  if let Some(failure) = mixed_withheld {
    return Err(failure);
  }
  Ok(remaining_reminder::with_reminder(decision, reminder, hook_event))
}

/// A failure's response carries only the error text the model reads.
fn string_response(error: &str) -> Map<String, Value> {
  let mut map = Map::new();
  map.insert("error".to_string(), json!(error));
  map
}

/// The saved path of a persisted Bash output, `None` when the output was not persisted.
fn persisted_output_path(tool_name: &str, response: &Map<String, Value>) -> Option<String> {
  if tool_name != SHELL_TOOL {
    return None;
  }
  response.get("persistedOutputPath").and_then(Value::as_str).map(str::to_string)
}

/// The exemption a Read keeps from the item a persisted Bash call read: the state records each
/// persisted output's saved path with the source call's exemption class, and a Read that names a
/// recorded path inherits it. `Some(exempt)` when the path matches a record, `None` when the
/// normal classes decide.
fn read_back_exemption(
  tool_name: &str,
  tool_input: &Map<String, Value>,
  state: &BudgetState,
) -> Option<Option<String>> {
  if tool_name != READ_TOOL {
    return None;
  }
  let path = tool_input.get(TOOL_INPUT_FILE_PATH).and_then(Value::as_str)?;
  state.persisted.iter().find(|entry| entry.path == path).map(|entry| entry.exempt.clone())
}

/// The withhold decision: the response's own shape with its text replaced by the notice. A Bash
/// response's stdout carries the notice and its stderr is emptied; a Read response's file content
/// carries the notice. Every other field stays as the tool returned it.
fn withhold_decision(tool_name: &str, response: &Map<String, Value>, notice: &str) -> Value {
  let mut map = response.clone();
  if tool_name == SHELL_TOOL {
    map.insert("stdout".to_string(), json!(notice));
    map.insert("stderr".to_string(), json!(""));
  } else if let Some(file) = map.get_mut("file").and_then(Value::as_object_mut) {
    file.insert("content".to_string(), json!(notice));
  }
  hook_io::hook_output(
    claude_launch::POST_TOOL_USE_HOOK_EVENT,
    [("updatedToolOutput", Value::Object(map))],
  )
}

/// The handoff sentence of a MixedWrite failure, with its leading space. Empty when the line can hand a read to nobody.
fn lead_handoff(agent_tool: bool, can_delegate: bool) -> &'static str {
  match (agent_tool, can_delegate) {
    (true, true) => {
      " When you act as a lead, hand each further read of large material to a subagent (the `Agent` tool) or to a repo-less worker with `--task-type script-run`."
    }
    (true, false) => {
      " When you act as a lead, hand each further read of large material to a subagent (the `Agent` tool)."
    }
    (false, true) => {
      " When you act as a lead, hand each further read of large material to a repo-less worker with `--task-type script-run`."
    }
    (false, false) => "",
  }
}

/// The session directory of a run directory: `sessions/<sid>/data/runs/<run>`.
fn session_dir_of(run_dir: &Path) -> &Path {
  layout::session_dir_of_run(run_dir)
    .expect("a run directory lies under its session's data directory")
}

/// The session's own rule files: existing markdown files named in backticks by its `CLAUDE.md` or by
/// another session rule file. Relative names use the directory of the file naming them. The session
/// memo is not a rule file. A session without a `CLAUDE.md` names none.
fn session_rule_files(run_dir: &Path) -> Result<Vec<String>, CliExit> {
  let session_dir = session_dir_of(run_dir);
  let path = session_dir.join(SESSION_RULES_FILE_NAME);
  let text = match std::fs::read_to_string(&path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => {
      return Err(CliExit::usage(format!("could not read {}: {error}", path.display())));
    }
  };
  let session_base = session_dir.to_string_lossy().into_owned();
  let mut rules: Vec<String> = Vec::new();
  let canonical = path
    .canonicalize()
    .map_err(|error| CliExit::usage(format!("could not resolve {}: {error}", path.display())))?;
  let mut visited = HashSet::from([canonical]);
  let mut pending = vec![(path, text)];
  while let Some((source, text)) = pending.pop() {
    let base = source.parent().expect("a rule file has a parent directory").to_string_lossy();
    for captures in backticked_md_pattern().captures_iter(&text) {
      if let Some(resolved) = resolve_token(&captures[1], Some(&base))
        && Path::new(&resolved).is_file()
        && !is_memo_path(&resolved, Some(&session_base))
        && !rules.contains(&resolved)
      {
        let path = Path::new(&resolved);
        let canonical = path.canonicalize().map_err(|error| {
          CliExit::usage(format!("could not resolve {}: {error}", path.display()))
        })?;
        if visited.insert(canonical) {
          let text = std::fs::read_to_string(path).map_err(|error| {
            CliExit::usage(format!("could not read {}: {error}", path.display()))
          })?;
          pending.push((path.to_path_buf(), text));
        }
        rules.push(resolved);
      }
    }
  }
  Ok(rules)
}

/// Whether a path names one of the session's rule files. Only a markdown path can name one.
fn is_session_rule_file(path: &str, cwd: Option<&str>, session_rules: &[String]) -> bool {
  path.ends_with(".md")
    && resolve_token(path, cwd).is_some_and(|resolved| session_rules.contains(&resolved))
}

/// The class of a Read: the path's own class, or a session rule file read whole. A read with `offset`
/// or `limit` is partial, so a partial read of a session rule file is not exempt.
fn read_class(
  path: &str,
  tool_input: &Map<String, Value>,
  cwd: Option<&str>,
  session_rules: &[String],
) -> Option<&'static str> {
  let whole = !PARTIAL_READ_FIELDS.iter().any(|field| tool_input.contains_key(*field));
  if let Some(class) = path_class(path, cwd) {
    return (class != "rule_skill" || whole).then_some(class);
  }
  (whole && is_session_rule_file(path, cwd, session_rules)).then_some("rule_skill")
}

/// Whether the command reads one rule file whole: `cat` with that one path, and no other command of material. A `cd`
/// prefix or a discarded output does not change it, and a pipe or a second command does.
fn is_whole_cat_of_rule_file(command: &str, cwd: Option<&str>, session_rules: &[String]) -> bool {
  let Some(commands) = material::material_commands(command, is_exempt_read) else {
    return false;
  };
  let [only] = commands.as_slice() else {
    return false;
  };
  match only.words.as_slice() {
    [cat, path] => {
      only.modelled
        && cat == "cat"
        && (path_class(path, cwd) == Some("rule_skill")
          || is_session_rule_file(path, cwd, session_rules))
    }
    _ => false,
  }
}

/// The Direct Work item a tool call reads, or `None` when its output is not exempt and the per-output limit applies.
fn exempt_class(
  tool_name: &str,
  tool_input: &Map<String, Value>,
  cwd: Option<&str>,
  session_rules: &[String],
) -> Option<String> {
  let named = match tool_name {
    READ_TOOL => tool_input.get(TOOL_INPUT_FILE_PATH).and_then(Value::as_str),
    SHELL_TOOL => tool_input.get("command").and_then(Value::as_str),
    _ => None,
  };
  // A write's outcome is the agent's own result: the names in its arguments do not make that output material.
  if tool_name == SHELL_TOOL {
    match named.map(charlie_calls) {
      Some(CharlieCalls::Writes) => return Some("write_outcome".to_string()),
      Some(CharlieCalls::MixedWrite) => return None,
      _ => {}
    }
  }
  if named.is_some_and(names_unresolved_decision_path) {
    return None;
  }
  let class = match tool_name {
    name if SUBAGENT_TOOL_NAMES.contains(&name) => Some("child_conclusion"),
    SKILL_TOOL => Some("rule_skill"),
    READ_TOOL => tool_input
      .get(TOOL_INPUT_FILE_PATH)
      .and_then(Value::as_str)
      .and_then(|p| read_class(p, tool_input, cwd, session_rules)),
    SHELL_TOOL => tool_input.get("command").and_then(Value::as_str).and_then(|c| {
      if is_whole_cat_of_rule_file(c, cwd, session_rules) {
        Some("rule_skill")
      } else {
        match bash_class(c, cwd) {
          Some("rule_skill") => None,
          class => class,
        }
      }
    }),
    _ => None,
  };
  class.map(str::to_string)
}

fn path_class(path: &str, cwd: Option<&str>) -> Option<&'static str> {
  if child_report_pattern().is_match(path) {
    return Some("child_conclusion");
  }
  if rule_path_pattern().is_match(path) {
    return Some("rule_skill");
  }
  if approval_path_pattern().is_match(path) {
    return Some("approval_object");
  }
  let resolved = resolve_token(path, cwd)?;
  if report_resolved_pattern().is_match(&resolved) {
    return Some("child_conclusion");
  }
  if approval_resolved_pattern().is_match(&resolved) {
    return Some("approval_object");
  }
  if is_memo_path(&resolved, cwd) {
    return Some("session_memo");
  }
  None
}

fn bash_class(command: &str, cwd: Option<&str>) -> Option<&'static str> {
  if let Some(class) = standalone_read_class(command) {
    return Some(class);
  }
  match charlie_calls(command) {
    CharlieCalls::Writes => return Some("write_outcome"),
    CharlieCalls::MixedWrite => return None,
    CharlieCalls::Coordination => return Some("status_decision"),
    CharlieCalls::Other => {}
  }
  // A run log is never a decision read: a command that names one is not exempt, whatever else it names.
  if names_run_log(command) {
    return None;
  }
  if child_report_pattern().is_match(command) {
    return Some("child_conclusion");
  }
  if rule_path_pattern().is_match(command) && !shell_reader_pattern().is_match(command) {
    return Some("rule_skill");
  }
  if approval_path_pattern().is_match(command) {
    return Some("approval_object");
  }
  let names = resolved_names(command, cwd);
  if let Some(candidate) = resolved_class(&names, cwd) {
    let existing_paths = named_existing_paths(command, cwd);
    if existing_paths.iter().all(|p| is_decision_path(p, cwd)) {
      return Some(candidate);
    }
  }
  None
}

/// How the segments of a Bash command relate to CharlieBot's verbs.
#[derive(Debug, PartialEq, Eq)]
enum CharlieCalls {
  /// Every segment is a write verb.
  Writes,
  /// A write verb shares the command with another segment.
  MixedWrite,
  /// Every segment is a coordination verb, and none writes.
  Coordination,
  /// Another command, or a command the segment split does not model.
  Other,
}

fn charlie_calls(command: &str) -> CharlieCalls {
  let Some(commands) = material::material_commands(command, is_exempt_read) else {
    return CharlieCalls::Other;
  };
  let args: Vec<Option<&[String]>> =
    commands.iter().map(|command| charliebot_args(&command.words)).collect();
  let writes = args.iter().filter(|args| args.is_some_and(is_write_segment)).count();
  let coordination = args.iter().filter(|args| args.is_some_and(is_coordination_segment)).count();
  if commands.is_empty() {
    CharlieCalls::Other
  } else if writes == commands.len() {
    CharlieCalls::Writes
  } else if writes > 0 {
    CharlieCalls::MixedWrite
  } else if coordination == commands.len() {
    CharlieCalls::Coordination
  } else {
    CharlieCalls::Other
  }
}

/// The arguments of a segment after its `charliebot` word, past any leading `NAME=value` assignments. `None` when the
/// segment runs another program.
fn charliebot_args(words: &[String]) -> Option<&[String]> {
  let start = words.iter().position(|word| !is_assignment(word))?;
  let program = Path::new(&words[start]).file_name()?;
  (program == "charliebot").then(|| &words[start + 1..])
}

fn is_assignment(word: &str) -> bool {
  word.split_once('=').is_some_and(|(name, _)| {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
      && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
  })
}

/// Whether a CharlieBot call's arguments are a write verb. `--help` is not a write, whatever verb it follows.
fn is_write_segment(args: &[String]) -> bool {
  !args.iter().any(|arg| arg == "--help" || arg == "-h")
    && WRITE_VERBS
      .iter()
      .any(|verb| args.len() >= verb.len() && verb.iter().zip(args).all(|(v, a)| *v == a.as_str()))
}

/// Whether a CharlieBot call's arguments are a coordination verb: the `session` verb with any subcommand but `dialog`
/// and `conclusion`, or one of the other coordination verbs.
fn is_coordination_segment(args: &[String]) -> bool {
  match args {
    [verb, subcommand, ..] if verb == SESSION_VERB => {
      subcommand != SESSION_DIALOG && subcommand != SESSION_CONCLUSION
    }
    [verb, ..] => COORDINATION_VERBS.contains(&verb.as_str()),
    [] => false,
  }
}

/// Whether a token of the command or the path names a decision path while it carries a glob (`*`, `?`, `[`) or a
/// `$` word. The hook cannot resolve such a word to the path a read opens, so the decision path's exemption does
/// not hold. The test is per token: a glob or `$` in another token (a sed regex, an unrelated variable) does not
/// change the command's class.
fn names_unresolved_decision_path(text: &str) -> bool {
  text
    .split_whitespace()
    .any(|token| token.contains(['*', '?', '[', '$']) && decision_name_pattern().is_match(token))
}

/// Whether the command names a run log, `events.jsonl` or `agent.raw.ndjson`. Quotes and backslashes go
/// first, as the shell would remove them, so `ev""ents.jsonl` names one too.
fn names_run_log(command: &str) -> bool {
  let words: String = command.chars().filter(|c| !matches!(c, '\'' | '"' | '\\')).collect();
  words.contains(RUN_EVENTS_NAME) || words.contains(RAW_LOG_NAME)
}

/// The class of a Bash call that is one exempt session read once its decoration is removed: a child's conclusion or the
/// user's words. A call with an input redirect passes as written, so it is not one.
fn standalone_read_class(command: &str) -> Option<&'static str> {
  let commands = material::material_commands(command, is_exempt_read)?;
  let [only] = commands.as_slice() else {
    return None;
  };
  if !only.modelled {
    return None;
  }
  session_read_class(charliebot_args(&only.words)?)
}

/// Whether a CharlieBot call is an exempt read: a coordination read, a child's conclusion or the user's words.
fn is_exempt_read(words: &[String]) -> bool {
  charliebot_args(words).is_some_and(|args| {
    !is_write_segment(args) && (is_coordination_segment(args) || session_read_class(args).is_some())
  })
}

/// The class of a session read that is its own CharlieBot call: a child's conclusion, or `session dialog --from user`.
fn session_read_class(args: &[String]) -> Option<&'static str> {
  match args {
    [verb, subcommand, ..] if verb == SESSION_VERB && subcommand == SESSION_CONCLUSION => {
      Some("child_conclusion")
    }
    [verb, subcommand, rest @ ..] if verb == SESSION_VERB && subcommand == SESSION_DIALOG => {
      let from_user = rest.windows(2).any(|w| w[0] == "--from" && w[1] == "user")
        || rest.iter().any(|a| a == "--from=user");
      from_user.then_some("user_words")
    }
    _ => None,
  }
}

fn resolve_token(tok: &str, base: Option<&str>) -> Option<String> {
  let home = paths::process_home_text().unwrap_or_default();
  let cb_home = std::env::var(home::CHARLIEBOT_HOME_ENV).unwrap_or_default();
  let mut s = tok.to_string();
  for (var, val) in [
    ("${CHARLIEBOT_HOME}", cb_home.as_str()),
    (home::DISPLAY_HOME, cb_home.as_str()),
    ("${HOME}", home.as_str()),
    ("$HOME", home.as_str()),
  ] {
    if s.starts_with(var) {
      s = format!("{}{}", val, &s[var.len()..]);
    }
  }
  if s.starts_with("~/") {
    s = format!("{}{}", home, &s[1..]);
  }
  if s.contains('$') {
    return None;
  }
  if !s.starts_with('/') {
    let base = base?;
    s = format!("{base}/{s}");
  }
  Some(posix_path::normpath(&s))
}

fn is_decision_path(path: &str, cwd: Option<&str>) -> bool {
  approval_resolved_pattern().is_match(path)
    || report_resolved_pattern().is_match(path)
    || rule_path_pattern().is_match(path)
    || is_memo_path(path, cwd)
}

/// Whether the path is the session memo: `memo.md` in the session directory, which is the working directory of a
/// manager turn. A worker run has no memo, and its working directory is a repository or scratch directory.
fn is_memo_path(path: &str, cwd: Option<&str>) -> bool {
  let Some(cwd) = cwd else {
    return false;
  };
  resolve_token(path, Some(cwd))
    .is_some_and(|resolved| Path::new(&resolved) == layout::memo_path(Path::new(cwd)))
}

fn resolved_names(command: &str, cwd: Option<&str>) -> Vec<String> {
  let mut base = cwd.map(str::to_string);
  let mut out = Vec::new();
  for seg in segment_split_pattern().split(command) {
    if let Some(captures) = cd_pattern().captures(seg)
      && let Some(target) = captures.get(1)
    {
      let nb = resolve_token(target.as_str(), base.as_deref());
      base = nb;
      continue;
    }
    for m in token_split_pattern().find_iter(seg) {
      let tok = m.as_str();
      if named_pattern().is_match(tok)
        && let Some(r) = resolve_token(tok, base.as_deref())
      {
        out.push(r);
      }
    }
  }
  out
}

fn named_existing_paths(command: &str, cwd: Option<&str>) -> Vec<String> {
  let mut base = cwd.map(str::to_string);
  let mut out = Vec::new();
  for seg in segment_split_pattern().split(command) {
    if let Some(captures) = cd_pattern().captures(seg)
      && let Some(target) = captures.get(1)
    {
      let nb = resolve_token(target.as_str(), base.as_deref());
      base = nb;
      continue;
    }
    for m in token_split_pattern().find_iter(seg) {
      let tok = m.as_str();
      if let Some(r) = resolve_token(tok, base.as_deref())
        && r != "/"
        && Path::new(&r).exists()
      {
        out.push(r);
      }
    }
  }
  out
}

fn resolved_class(paths: &[String], cwd: Option<&str>) -> Option<&'static str> {
  if paths.iter().any(|p| report_resolved_pattern().is_match(p)) {
    return Some("child_conclusion");
  }
  if paths.iter().any(|p| approval_resolved_pattern().is_match(p)) {
    return Some("approval_object");
  }
  if paths.iter().any(|p| is_memo_path(p, cwd)) {
    return Some("session_memo");
  }
  None
}

/// The characters a successful Bash or Read result puts in front of the model, which the per-output limit measures. Bash
/// reads its `stdout` and `stderr`; a persisted output measures the `<persisted-output>` wrapper and the first-2KB preview
/// the model reads instead of the whole `stdout`. A Read measures its `file.content` for a text result and nothing for
/// an image or PDF; any other Read result measures all its string values, except base64 data.
fn result_chars(tool_name: &str, response: &Map<String, Value>) -> usize {
  if tool_name == SHELL_TOOL {
    let stderr = response.get("stderr").and_then(Value::as_str).unwrap_or("");
    let stderr = stderr.chars().count();
    let stdout = response.get("stdout").and_then(Value::as_str).unwrap_or("");
    return match persisted_output_path(tool_name, response) {
      Some(path) => {
        persisted_wrapper_chars(&path, response.get("persistedOutputSize").and_then(Value::as_u64))
          + preview_chars(stdout)
          + stderr
      }
      None => stdout.chars().count() + stderr,
    };
  }
  match response.get("type").and_then(Value::as_str).unwrap_or("") {
    "text" => response
      .get("file")
      .and_then(|file| file.get("content"))
      .and_then(Value::as_str)
      .unwrap_or("")
      .chars()
      .count(),
    "image" | "pdf" => 0,
    _ => map_leaves(response, None),
  }
}

/// The characters of the `<persisted-output>` wrapper Claude Code renders around the preview: the
/// framing, the "Output too large" sentence — which carries the byte size and the saved path — and
/// the ellipsis line that follows a cut preview.
fn persisted_wrapper_chars(path: &str, output_bytes: Option<u64>) -> usize {
  let size_text = output_bytes.map_or(String::new(), persisted_size_text);
  "<persisted-output>\n".len()
    + format!("Output too large ({size_text}). Full output saved to: {path}\n\n").chars().count()
    + "Preview (first 2KB):\n".len()
    + "\n...\n".len()
    + "</persisted-output>".len()
}

/// The byte-size text of Claude Code's "Output too large" sentence: kilobytes at base 1024, with
/// one decimal past 10 KB and none below it.
fn persisted_size_text(bytes: u64) -> String {
  let kb = bytes as f64 / 1024.0;
  if kb >= 1024.0 {
    format!("{:.1}MB", kb / 1024.0)
  } else if kb >= 10.0 {
    format!("{kb:.1}KB")
  } else {
    format!("{:.0}KB", kb)
  }
}

/// The preview Claude Code shows of a persisted output: the output's first 2,000 characters, cut
/// back to the last line end when that line end lies past the preview's halfway mark.
fn preview_chars(stdout: &str) -> usize {
  let total = stdout.chars().count();
  if total <= PERSISTED_PREVIEW_CHARS {
    return total;
  }
  let prefix: Vec<char> = stdout.chars().take(PERSISTED_PREVIEW_CHARS).collect();
  match prefix.iter().rposition(|&c| c == '\n') {
    Some(at) if at > PERSISTED_PREVIEW_CHARS / 2 => at,
    _ => PERSISTED_PREVIEW_CHARS,
  }
}

/// The string values of a response object, except base64 data. A map's own key does not reach its
/// values: each value's exclusion key is the name it sits under.
fn map_leaves(map: &Map<String, Value>, _key: Option<&str>) -> usize {
  map.iter().map(|(name, item)| leaves(item, Some(name.as_str()))).sum()
}

/// The string values of one JSON value, except base64 data; arrays and objects recurse.
fn leaves(value: &Value, key: Option<&str>) -> usize {
  match value {
    Value::String(text) => {
      if matches!(key, Some("base64") | Some("data")) {
        0
      } else {
        text.chars().count()
      }
    }
    Value::Array(items) => items.iter().map(|item| leaves(item, key)).sum(),
    Value::Object(map) => map_leaves(map, key),
    _ => 0,
  }
}

/// Read the state, apply one update under the exclusive lock, and write it back when it changed.
fn update_state(
  run_dir: &Path,
  update: impl FnOnce(&mut BudgetState),
) -> Result<BudgetState, CliExit> {
  let _lock = lock_state(run_dir)?;
  let path = run_dir.join(STATE_FILE_NAME);
  let mut state = read_state(&path)?;
  update(&mut state);
  let text = serde_json::to_string_pretty(&state)
    .map_err(|error| CliExit::usage(format!("could not write {}: {error}", path.display())))?;
  if std::fs::read(&path).ok().as_deref() != Some(text.as_bytes()) {
    // Atomic, so a failed write (disk full) leaves the previous complete state in place.
    fsutil::atomic_write_text(&path, &text)
      .map_err(|error| CliExit::usage(format!("could not write {}: {error}", path.display())))?;
  }
  Ok(state)
}

fn read_state(path: &Path) -> Result<BudgetState, CliExit> {
  match std::fs::read(path) {
    Ok(bytes) => serde_json::from_slice(&bytes)
      .map_err(|error| CliExit::usage(format!("could not read {}: {error}", path.display()))),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(BudgetState::default()),
    Err(error) => Err(CliExit::usage(format!("could not read {}: {error}", path.display()))),
  }
}

/// The exclusive state lock, held to the end of the read-modify-write. Parallel tool calls' hooks run concurrently, and
/// each one's update is then atomic.
fn lock_state(run_dir: &Path) -> Result<ExclusiveLock, CliExit> {
  let path = run_dir.join(LOCK_FILE_NAME);
  fsutil::lock_exclusive(&path)
    .map_err(|error| CliExit::usage(format!("could not lock {}: {error}", path.display())))
}

macro_rules! hook_pattern {
  ($name:ident, $text:expr) => {
    fn $name() -> &'static Regex {
      static PATTERN: OnceLock<Regex> = OnceLock::new();
      PATTERN.get_or_init(|| Regex::new($text).expect("the exemption pattern is valid"))
    }
  };
}

hook_pattern!(rule_path_pattern, RULE_PATH);
hook_pattern!(approval_path_pattern, APPROVAL_PATH);
hook_pattern!(child_report_pattern, CHILD_REPORT);
hook_pattern!(backticked_md_pattern, BACKTICKED_MD);
hook_pattern!(shell_reader_pattern, SHELL_READERS);
hook_pattern!(approval_resolved_pattern, r"/artifacts/(plan|understanding)_[^/]*\.html$");
hook_pattern!(report_resolved_pattern, r"/data/runs/[^/]+/(report|findings)\.md$");
hook_pattern!(
  named_pattern,
  r"((plan|understanding)_[^/]*\.html$|(report|findings)\.md$|memo\.md$)"
);
hook_pattern!(cd_pattern, r"^\s*cd\s+([^\s]+)\s*$");
hook_pattern!(segment_split_pattern, r"&&|\|\||;|\n|\|");
hook_pattern!(token_split_pattern, r#"[^\s'"'`|;&<>()=,]+"#);
hook_pattern!(decision_name_pattern, DECISION_NAME);

#[cfg(test)]
mod tests {
  mod atomic_write_tests;
  mod material_tests;
  mod mixed_write_tests;

  use std::io::Cursor;
  use std::path::PathBuf;
  use std::sync::{Arc, Barrier};

  use serde_json::json;
  use tempfile::TempDir;

  use super::*;

  /// A synthetic CharlieBot home with one existing run directory. The temp dir lives as long as
  /// the struct: dropping it deletes the run directory.
  pub(super) struct RunHome {
    _home: TempDir,
    run_dir: PathBuf,
  }

  impl RunHome {
    pub(super) fn new() -> RunHome {
      let home = tempfile::tempdir().unwrap();
      let run_dir = home
        .path()
        .join("sessions")
        .join("synthetic-session")
        .join("data")
        .join("runs")
        .join("synthetic-run");
      std::fs::create_dir_all(&run_dir).unwrap();
      RunHome { _home: home, run_dir }
    }

    pub(super) fn state(&self) -> BudgetState {
      serde_json::from_slice(&std::fs::read(self.run_dir.join(STATE_FILE_NAME)).unwrap()).unwrap()
    }

    fn session_dir(&self) -> &Path {
      session_dir_of(&self.run_dir)
    }
  }

  pub(super) fn run_event(home: &RunHome, event: &Value) -> (Result<(), CliExit>, Vec<u8>) {
    run_event_with_flags(home, event, false, false)
  }

  fn run_event_with_flags(
    home: &RunHome,
    event: &Value,
    agent_tool: bool,
    can_delegate: bool,
  ) -> (Result<(), CliExit>, Vec<u8>) {
    let mut output = Vec::new();
    let result = run(
      &mut Cursor::new(serde_json::to_string(event).unwrap().into_bytes()),
      &home.run_dir,
      agent_tool,
      can_delegate,
      &SecretMask::default(),
      &mut output,
    );
    (result, output)
  }

  pub(super) fn bash_event(command: impl Into<String>, stdout: impl Into<String>) -> Value {
    json!({
      "hook_event_name": "PostToolUse",
      "tool_name": "Bash",
      "tool_input": {"command": command.into()},
      "tool_use_id": "toolu_01",
      "tool_response": {"stdout": stdout.into(), "stderr": "", "interrupted": false, "isImage": false, "noOutputExpected": false}
    })
  }

  fn bash_event_with_cwd(
    command: impl Into<String>,
    stdout: impl Into<String>,
    cwd: &str,
  ) -> Value {
    json!({
      "hook_event_name": "PostToolUse",
      "tool_name": "Bash",
      "cwd": cwd,
      "tool_input": {"command": command.into()},
      "tool_use_id": "toolu_01",
      "tool_response": {"stdout": stdout.into(), "stderr": "", "interrupted": false, "isImage": false, "noOutputExpected": false}
    })
  }

  pub(super) fn read_event(file_path: &str, content: &str) -> Value {
    json!({
      "hook_event_name": "PostToolUse",
      "tool_name": "Read",
      "tool_input": {"file_path": file_path},
      "tool_use_id": "toolu_02",
      "tool_response": {"type": "text", "file": {"filePath": file_path, "content": content}}
    })
  }

  fn read_event_with_cwd(file_path: &str, content: &str, cwd: &str) -> Value {
    json!({
      "hook_event_name": "PostToolUse",
      "tool_name": "Read",
      "cwd": cwd,
      "tool_input": {"file_path": file_path},
      "tool_use_id": "toolu_02",
      "tool_response": {"type": "text", "file": {"filePath": file_path, "content": content}}
    })
  }

  pub(super) fn decision_of(output: &[u8]) -> Value {
    serde_json::from_slice(output).unwrap()
  }

  /// The withheld notice of an output of `size` characters, on a line with no handoff.
  fn withhold_text(size: usize) -> String {
    withhold_notice(size, false, false)
  }

  #[test]
  fn a_bash_output_at_the_limit_passes_whole_and_prints_nothing() {
    let home = RunHome::new();
    let (result, output) =
      run_event(&home, &bash_event("at-limit", "x".repeat(OUTPUT_LIMIT_CHARS)));
    result.unwrap();
    assert!(output.is_empty());
    // The limit is per output: a second output of the same size, after the first, passes too.
    let (result, output) =
      run_event(&home, &bash_event("at-limit-again", "x".repeat(OUTPUT_LIMIT_CHARS)));
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  #[test]
  fn a_bash_output_one_character_over_the_limit_is_withheld_with_the_notice() {
    let home = RunHome::new();
    let stdout = "x".repeat(OUTPUT_LIMIT_CHARS + 1);
    let (result, output) = run_event(&home, &bash_event("big", &stdout));
    result.unwrap();
    let decision = decision_of(&output);
    let replaced = &decision["hookSpecificOutput"]["updatedToolOutput"];
    assert_eq!(replaced["stdout"].as_str().unwrap(), withhold_text(OUTPUT_LIMIT_CHARS + 1));
    assert!(replaced["stdout"].as_str().unwrap().starts_with("Output withheld: 12001 characters"));
    assert_eq!(replaced["stderr"].as_str().unwrap(), "");
    assert_eq!(replaced["interrupted"], json!(false));
    assert_eq!(decision["hookSpecificOutput"]["hookEventName"], json!("PostToolUse"));
    let state = home.state();
    assert_eq!(state.withheld.len(), 1);
    assert_eq!(state.withheld[0].tool_use_id, "toolu_01");
    assert_eq!(state.withheld[0].chars, OUTPUT_LIMIT_CHARS + 1);
  }

  #[test]
  fn a_first_output_of_20000_characters_is_withheld() {
    let home = RunHome::new();
    let (result, output) = run_event(&home, &bash_event("first", "x".repeat(20_000)));
    result.unwrap();
    assert!(
      decision_of(&output)["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap()
        .starts_with("Output withheld: 20000 characters")
    );
  }

  #[test]
  fn a_read_at_the_limit_passes_and_one_character_over_is_withheld() {
    let home = RunHome::new();
    let (result, output) =
      run_event(&home, &read_event("/repo/notes/at.md", &"y".repeat(OUTPUT_LIMIT_CHARS)));
    result.unwrap();
    assert!(output.is_empty());
    let (result, output) =
      run_event(&home, &read_event("/repo/notes/over.md", &"y".repeat(OUTPUT_LIMIT_CHARS + 1)));
    result.unwrap();
    assert!(
      decision_of(&output)["hookSpecificOutput"]["updatedToolOutput"]["file"]["content"]
        .as_str()
        .unwrap()
        .starts_with("Output withheld: 12001 characters")
    );
  }

  /// The limit counts characters: 12,000 Chinese characters are 36,000 bytes and still pass whole.
  #[test]
  fn the_limit_counts_characters_not_bytes() {
    let home = RunHome::new();
    let (result, output) = run_event(&home, &bash_event("zh-at", "中".repeat(OUTPUT_LIMIT_CHARS)));
    result.unwrap();
    assert!(output.is_empty());
    let (result, output) =
      run_event(&home, &bash_event("zh-over", "中".repeat(OUTPUT_LIMIT_CHARS + 1)));
    result.unwrap();
    assert!(
      decision_of(&output)["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap()
        .starts_with("Output withheld: 12001 characters")
    );
  }

  /// A state file the previous build wrote, with its spent total and notice count, is read without error, and a small
  /// output passes under it.
  #[test]
  fn a_state_file_from_the_previous_build_is_read_and_a_small_output_passes() {
    let home = RunHome::new();
    let previous = json!({"counted": 20_000, "notices": 2, "withheld": [], "persisted": []});
    std::fs::write(home.run_dir.join(STATE_FILE_NAME), previous.to_string()).unwrap();
    let (result, output) = run_event(&home, &bash_event("small", "s".repeat(100)));
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  #[test]
  fn an_exempt_read_of_a_skill_file_passes_at_any_size() {
    let home = RunHome::new();
    let (result, output) =
      run_event(&home, &read_event("/repo/skills/charliebot/SKILL.md", &"y".repeat(20_000)));
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  /// Writes a session's `CLAUDE.md` naming a line rule file and a shared rule file, both outside the
  /// rule-path fragments, and returns the two files' paths. `LINE_RULES` and `COMMON_RULES` in
  /// `claude_md` stand for the paths.
  fn session_with_rules(home: &RunHome, claude_md: &str) -> (String, String) {
    let line_rules = home.session_dir().join("lines").join("goal_line_shared.md");
    let common_rules = home.session_dir().join("shared").join("research_rules_common.md");
    std::fs::create_dir_all(line_rules.parent().unwrap()).unwrap();
    std::fs::create_dir_all(common_rules.parent().unwrap()).unwrap();
    std::fs::write(&line_rules, "x".repeat(3_000)).unwrap();
    std::fs::write(&common_rules, "y".repeat(4_000)).unwrap();
    let text = claude_md
      .replace("LINE_RULES", &line_rules.to_string_lossy())
      .replace("COMMON_RULES", &common_rules.to_string_lossy());
    std::fs::write(home.session_dir().join(SESSION_RULES_FILE_NAME), text).unwrap();
    (line_rules.to_string_lossy().into_owned(), common_rules.to_string_lossy().into_owned())
  }

  #[test]
  fn a_session_rule_file_read_whole_passes_at_any_size() {
    let home = RunHome::new();
    let (line_rules, common_rules) =
      session_with_rules(&home, "The rules are `LINE_RULES` and `COMMON_RULES`.");
    let (result, output) = run_event(&home, &read_event(&line_rules, &"x".repeat(20_000)));
    result.unwrap();
    assert!(output.is_empty());
    let (result, output) = run_event(&home, &read_event(&common_rules, &"y".repeat(20_000)));
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  #[test]
  fn referenced_rules_are_transitive_and_cycles_stop() {
    let home = RunHome::new();
    let session = home.session_dir();
    let nested = session.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let a = nested.join("A.md");
    let b = session.join("B.md");
    let c = nested.join("C.md");
    let d = session.join("D.md");
    let e = session.join("E.md");
    let memo = session.join("memo.md");
    std::fs::write(session.join(SESSION_RULES_FILE_NAME), "`nested/A.md`").unwrap();
    std::fs::write(&a, format!("`{}` `C.md` `../memo.md` `missing.md`", b.display())).unwrap();
    std::fs::write(&b, "`D.md`").unwrap();
    std::fs::write(&c, "`A.md`").unwrap();
    std::fs::write(&d, "`B.md`").unwrap();
    std::fs::write(&e, "unlisted").unwrap();
    std::fs::write(&memo, "`E.md`").unwrap();

    let rules = session_rule_files(&home.run_dir).unwrap();
    assert_eq!(rules.len(), 4);
    assert!(!rules.contains(&memo.to_string_lossy().into_owned()));
    for path in [&b, &c, &d] {
      let (result, output) =
        run_event(&home, &read_event(&path.to_string_lossy(), &"x".repeat(20_000)));
      result.unwrap();
      assert!(output.is_empty());
    }
    // An unlisted file is ordinary material: over the limit, it is withheld.
    let (result, output) = run_event(&home, &read_event(&e.to_string_lossy(), &"x".repeat(20_000)));
    result.unwrap();
    assert!(output.starts_with(b"{"), "{}", String::from_utf8_lossy(&output));
    assert_eq!(home.state().withheld.len(), 1);
    // A partial read of a listed rule file is not exempt, so it is withheld over the limit too.
    let mut partial = read_event(&a.to_string_lossy(), &"x".repeat(20_000));
    partial["tool_input"]["limit"] = json!(40);
    let (result, output) = run_event(&home, &partial);
    result.unwrap();
    assert!(output.starts_with(b"{"), "{}", String::from_utf8_lossy(&output));
    assert_eq!(home.state().withheld.len(), 2);
  }

  #[test]
  fn a_partial_read_of_a_session_rule_file_is_withheld_over_the_limit() {
    let home = RunHome::new();
    let (line_rules, _) = session_with_rules(&home, "The rules are `LINE_RULES`.");
    let mut partial = read_event(&line_rules, &"x".repeat(OUTPUT_LIMIT_CHARS + 1));
    partial["tool_input"]["limit"] = json!(40);
    let (result, output) = run_event(&home, &partial);
    result.unwrap();
    assert!(
      decision_of(&output)["hookSpecificOutput"]["updatedToolOutput"]["file"]["content"]
        .as_str()
        .unwrap()
        .starts_with("Output withheld")
    );
  }

  #[test]
  fn partial_reads_of_path_matched_rule_and_skill_files_are_withheld_over_the_limit() {
    let home = RunHome::new();
    let mut partial = read_event("/repo/prompts/master.md", &"x".repeat(20_000));
    partial["tool_input"]["offset"] = json!(10);
    let (result, output) = run_event(&home, &partial);
    result.unwrap();
    assert!(!output.is_empty());

    let mut partial = read_event("/repo/skills/charliebot/SKILL.md", &"y".repeat(20_000));
    partial["tool_input"]["limit"] = json!(40);
    let (result, output) = run_event(&home, &partial);
    result.unwrap();
    assert!(!output.is_empty());

    let (result, output) =
      run_event(&home, &bash_event("sed -n '1,5p' /repo/CLAUDE.md", "z".repeat(20_000)));
    result.unwrap();
    assert!(!output.is_empty());
    assert_eq!(home.state().withheld.len(), 3);
  }

  #[test]
  fn a_whole_cat_of_a_session_rule_file_passes_and_a_piped_one_is_withheld_over_the_limit() {
    let home = RunHome::new();
    let (line_rules, _) = session_with_rules(&home, "The rules are `LINE_RULES`.");
    let (result, output) =
      run_event(&home, &bash_event(format!("cat {line_rules}"), "x".repeat(20_000)));
    result.unwrap();
    assert!(output.is_empty());
    let (result, output) =
      run_event(&home, &bash_event(format!("cat {line_rules} | head -5"), "x".repeat(20_000)));
    result.unwrap();
    assert!(!output.is_empty());
  }

  #[test]
  fn a_markdown_file_the_session_rules_do_not_name_is_withheld_over_the_limit() {
    let home = RunHome::new();
    session_with_rules(&home, "The rules are `skills/x/y.md` and nothing else.");
    let stray = home.session_dir().join("ledger.md");
    std::fs::write(&stray, "z".repeat(20_000)).unwrap();
    let (result, output) =
      run_event(&home, &read_event(&stray.to_string_lossy(), &"z".repeat(20_000)));
    result.unwrap();
    assert!(!output.is_empty());
  }

  #[test]
  fn an_over_limit_read_is_replaced_in_file_content() {
    let home = RunHome::new();
    let path = "/repo/notes/material.md";
    let (result, output) = run_event(&home, &read_event(path, &"y".repeat(20_000)));
    result.unwrap();
    let decision = decision_of(&output);
    let replaced = &decision["hookSpecificOutput"]["updatedToolOutput"];
    assert_eq!(replaced["file"]["content"].as_str().unwrap(), withhold_text(20_000));
    assert_eq!(replaced["file"]["filePath"].as_str().unwrap(), path);
    assert_eq!(home.state().withheld[0].tool_name, "Read");
  }

  #[test]
  fn a_failure_passes_whole_at_any_size_with_no_notice() {
    let home = RunHome::new();
    let error = "e".repeat(20_000);
    let event = json!({
      "hook_event_name": "PostToolUseFailure",
      "tool_name": "Bash",
      "tool_input": {"command": "ls /nonexistent_zz_dir"},
      "tool_use_id": "toolu_03",
      "error": error
    });
    let (result, output) = run_event(&home, &event);
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  #[test]
  fn a_non_withholdable_tool_output_passes_whole_at_any_size_with_no_notice() {
    let home = RunHome::new();
    let event = json!({
      "hook_event_name": "PostToolUse",
      "tool_name": "WebFetch",
      "tool_input": {"url": "https://example.invalid"},
      "tool_use_id": "toolu_04",
      "tool_response": {"result": "w".repeat(20_000)}
    });
    let (result, output) = run_event(&home, &event);
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  #[test]
  fn eight_concurrent_over_limit_outputs_are_all_withheld_and_recorded() {
    let home = RunHome::new();
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for index in 0..8 {
      let run_dir = home.run_dir.clone();
      let stdout = "z".repeat(OUTPUT_LIMIT_CHARS + 1);
      let barrier = Arc::clone(&barrier);
      handles.push(std::thread::spawn(move || {
        let _ = barrier.wait();
        let event = json!({
          "hook_event_name": "PostToolUse",
          "tool_name": "Bash",
          "tool_input": {"command": format!("echo {index}")},
          "tool_use_id": format!("toolu_{index}"),
          "tool_response": {"stdout": stdout, "stderr": "", "interrupted": false, "isImage": false, "noOutputExpected": false}
        });
        let mut output = Vec::new();
        run(&mut Cursor::new(serde_json::to_string(&event).unwrap().into_bytes()), &run_dir, false, false, &SecretMask::default(), &mut output)
          .unwrap();
        output
      }));
    }
    for handle in handles {
      assert!(!handle.join().unwrap().is_empty());
    }
    assert_eq!(home.state().withheld.len(), 8);
  }

  /// A SessionStart from a turn started before the compaction reset was dropped is accepted and passes nothing.
  #[test]
  fn a_session_start_event_is_accepted_and_passes_nothing() {
    let home = RunHome::new();
    let event =
      json!({"hook_event_name": "SessionStart", "source": "compact", "session_id": "synthetic"});
    let (result, output) = run_event(&home, &event);
    result.unwrap();
    assert!(output.is_empty());
    assert!(!home.run_dir.join(STATE_FILE_NAME).exists(), "the event writes no state");
  }

  #[test]
  fn invalid_input_missing_run_dir_and_missing_fields_exit_2() {
    let home = RunHome::new();
    let missing = RunHome::new();
    let run_dir = missing.run_dir.clone();
    std::fs::remove_dir(&missing.run_dir).unwrap();
    let no_run_id = json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {}, "tool_response": {}});
    let cases: Vec<(Value, PathBuf, &str)> = vec![
      (json!({"no_event": true}), home.run_dir.clone(), "hook_event_name"),
      (json!({"hook_event_name": "PostToolUse"}), home.run_dir.clone(), "tool_name"),
      (no_run_id, home.run_dir.clone(), "tool_use_id"),
      (bash_event("ls", "out"), run_dir, "run directory"),
    ];
    for (event, run_dir, needle) in cases {
      let mut output = Vec::new();
      let error = run(
        &mut Cursor::new(event.to_string().into_bytes()),
        &run_dir,
        false,
        false,
        &SecretMask::default(),
        &mut output,
      )
      .unwrap_err();
      assert_eq!(error.code, 2, "{needle}");
      assert!(error.body["error"].as_str().unwrap().contains(needle), "{error:?}");
      assert!(output.is_empty());
    }
    let mut output = Vec::new();
    let error = run(
      &mut Cursor::new(b"not json".to_vec()),
      &home.run_dir,
      false,
      false,
      &SecretMask::default(),
      &mut output,
    )
    .unwrap_err();
    assert_eq!(error.code, 2);
    assert!(error.body["error"].as_str().unwrap().starts_with("invalid hook JSON:"));
  }

  /// The observed shape of a persisted Bash response: the full stdout is truncated in the response
  /// while `persistedOutputPath` and `persistedOutputSize` name the saved full text.
  fn persisted_bash_event(
    command: &str,
    stdout: &str,
    saved_path: &str,
    output_bytes: u64,
  ) -> Value {
    let mut event = bash_event(command, stdout);
    let response = event.get_mut("tool_response").unwrap().as_object_mut().unwrap();
    response.insert("persistedOutputPath".to_string(), json!(saved_path));
    response.insert("persistedOutputSize".to_string(), json!(output_bytes));
    event
  }

  #[test]
  fn a_persisted_bash_output_measures_its_wrapper_and_preview_not_the_whole_stdout() {
    let home = RunHome::new();
    let saved = "/claude/projects/cwd/session/tool-results/b5ddrnipe.txt";
    let stdout = "x".repeat(20_000);
    let event = persisted_bash_event("big-report", &stdout, saved, 157_913);
    // The wrapper (framing, size sentence with the saved path, ellipsis line) plus the 2,000-char
    // preview, and not the 20,000-character stdout.
    let expected = persisted_wrapper_chars(saved, Some(157_913)) + 2_000;
    assert_eq!(result_chars(SHELL_TOOL, event["tool_response"].as_object().unwrap()), expected);
    let (result, output) = run_event(&home, &event);
    result.unwrap();
    assert!(output.is_empty(), "the model reads the wrapper and the preview, which fit the limit");
    assert_eq!(home.state().persisted.len(), 1);
    assert_eq!(home.state().persisted[0].path, saved);
    assert_eq!(home.state().persisted[0].exempt, None);
  }

  #[test]
  fn a_persisted_preview_cut_backs_to_the_last_line_end_past_halfway() {
    // A preview whose 2,000-character window holds a line end past the halfway mark cuts there,
    // before the line end itself.
    let line = "a".repeat(1_500);
    let stdout = format!("{line}\n{}", "b".repeat(20_000));
    assert_eq!(preview_chars(&stdout), 1_500);
    // Without such a line end the window holds the full 2,000 characters.
    assert_eq!(preview_chars(&"b".repeat(20_000)), 2_000);
    // A short output is its own preview.
    assert_eq!(preview_chars("short"), 5);
    // Multibyte UTF-8 characters: line end past halfway in character count (1,500 chars > 1,000).
    let prefix = "中".repeat(1_500);
    let stdout = format!("{prefix}\n{}", "中".repeat(2_000));
    assert_eq!(preview_chars(&stdout), 1_500);
    // Multibyte UTF-8 characters: line end before halfway in character count (500 chars <= 1,000)
    // keeps the full 2,000 characters even though byte offset (1,500) exceeds 1,000.
    let prefix = "中".repeat(500);
    let stdout = format!("{prefix}\n{}", "中".repeat(2_000));
    assert_eq!(preview_chars(&stdout), 2_000);
  }

  #[test]
  fn a_read_of_a_recorded_persisted_path_is_its_own_read_withheld_over_the_limit() {
    let home = RunHome::new();
    let saved = "/claude/projects/cwd/session/tool-results/bnf8vgdna.txt";
    let stdout = "x".repeat(20_000);
    let (result, output) =
      run_event(&home, &persisted_bash_event("big-grep", &stdout, saved, 36_791));
    result.unwrap();
    assert!(output.is_empty());
    // The read-back of a non-exempt source is its own read: over the limit, it is withheld.
    let (result, output) =
      run_event(&home, &read_event(saved, &"y".repeat(OUTPUT_LIMIT_CHARS + 1)));
    result.unwrap();
    let decision = decision_of(&output);
    assert_eq!(
      decision["hookSpecificOutput"]["updatedToolOutput"]["file"]["content"].as_str().unwrap(),
      withhold_text(OUTPUT_LIMIT_CHARS + 1)
    );
    // The record of the source call stays.
    assert_eq!(home.state().persisted[0].path, saved);
  }

  #[test]
  fn a_read_of_a_recorded_persisted_path_keeps_its_source_exemption() {
    let home = RunHome::new();
    let plan = "/charliebot/sessions/some-session/artifacts/plan_manager-direct-read-check_v3.html";
    let saved = "/claude/projects/cwd/session/tool-results/b805t93n6.txt";
    let command = format!("python3 -c 'extract text' {plan}");
    let stdout = "x".repeat(20_000);
    let (result, output) =
      run_event(&home, &persisted_bash_event(&command, &stdout, saved, 50_000));
    result.unwrap();
    assert!(output.is_empty(), "an exempt source is not withheld");
    assert_eq!(home.state().persisted[0].exempt.as_deref(), Some("approval_object"));
    // The read-back of the exempt source stays readable at any size.
    let (result, output) = run_event(&home, &read_event(saved, &"y".repeat(20_000)));
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  #[test]
  fn a_non_persisted_bash_output_is_measured_as_stdout_plus_stderr() {
    let home = RunHome::new();
    let mut event = bash_event("echo hi", "s".repeat(OUTPUT_LIMIT_CHARS - 10));
    event["tool_response"]["stderr"] = json!("w".repeat(50));
    let (result, output) = run_event(&home, &event);
    result.unwrap();
    assert!(!output.is_empty(), "stdout and stderr together are over the limit");
    assert_eq!(home.state().withheld[0].chars, OUTPUT_LIMIT_CHARS + 40);
  }

  #[test]
  fn exempt_classes_match_the_direct_work_items() {
    let plan = "/charliebot/sessions/s/artifacts/understanding_topic_v2.html";
    let cases: Vec<(&str, Value, Option<&str>)> = vec![
      ("Agent", json!({}), Some("child_conclusion")),
      ("Skill", json!({"skill": "charliebot"}), Some("rule_skill")),
      ("Read", json!({"file_path": "/repo/skills/x/SKILL.md"}), Some("rule_skill")),
      ("Read", json!({"file_path": "/repo/prompts/master.md"}), Some("rule_skill")),
      ("Read", json!({"file_path": "/repo/CLAUDE.md"}), Some("rule_skill")),
      ("Read", json!({"file_path": plan}), Some("approval_object")),
      ("Read", json!({"file_path": "/repo/src/main.rs"}), None),
      (
        "Read",
        json!({"file_path": "/home/sessions/s/data/runs/r/report.md"}),
        Some("child_conclusion"),
      ),
      ("Bash", json!({"command": "charliebot session tree --root s"}), Some("status_decision")),
      ("Bash", json!({"command": "charliebot session dialog s"}), None),
      ("Bash", json!({"command": "charliebot taste query --domain app"}), Some("status_decision")),
      ("Bash", json!({"command": "cat /repo/CLAUDE.md"}), Some("rule_skill")),
      // A reader's selection of a rule file is not exempt: its output is a selection, not the material.
      ("Bash", json!({"command": "grep -n budget /repo/CLAUDE.md"}), None),
      ("Bash", json!({"command": "git log -- prompts/"}), None),
      ("Bash", json!({"command": format!("cat {plan}")}), Some("approval_object")),
      ("Bash", json!({"command": "make test"}), None),
      ("Write", json!({"file_path": "/repo/x.rs"}), None),
    ];
    for (tool_name, tool_input, expected) in cases {
      let input = tool_input.as_object().unwrap().clone();
      assert_eq!(
        exempt_class(tool_name, &input, None, &[]).as_deref(),
        expected,
        "{tool_name} {tool_input}"
      );
    }
  }

  /// The session memo is decision material: its read passes at any size, while a `session dialog` read is ordinary
  /// material and is withheld over the limit.
  #[test]
  fn a_read_of_the_session_memo_passes_at_any_size_and_a_session_dialog_read_is_withheld_over_the_limit()
   {
    let home = RunHome::new();
    let session_dir = home.run_dir.ancestors().nth(3).unwrap().to_path_buf();
    let memo = layout::memo_path(&session_dir);
    std::fs::write(&memo, "memo\n").unwrap();
    let cwd = session_dir.to_string_lossy().into_owned();

    for (case, event) in [
      ("absolute", read_event_with_cwd(&memo.to_string_lossy(), &"m".repeat(20_000), &cwd)),
      ("relative", read_event_with_cwd("memo.md", &"m".repeat(20_000), &cwd)),
      ("bash", bash_event_with_cwd("cat memo.md", "m".repeat(20_000), &cwd)),
    ] {
      let (result, output) = run_event(&home, &event);
      result.unwrap();
      assert!(output.is_empty(), "the {case} memo read is not withheld");
    }

    let (result, output) = run_event(
      &home,
      &bash_event_with_cwd(
        "charliebot session dialog --turns 2",
        "d".repeat(OUTPUT_LIMIT_CHARS + 1),
        &cwd,
      ),
    );
    result.unwrap();
    assert!(!output.is_empty(), "a session dialog read is withheld over the limit");
  }

  #[test]
  fn the_write_tools_and_base64_data_are_never_withheld() {
    let home = RunHome::new();
    let event = json!({
      "hook_event_name": "PostToolUse",
      "tool_name": "Write",
      "tool_input": {"file_path": "/repo/x.rs", "content": "x".repeat(20_000)},
      "tool_use_id": "toolu_05",
      "tool_response": {"filesEdited": ["/repo/x.rs"]}
    });
    let (result, output) = run_event(&home, &event);
    result.unwrap();
    assert!(output.is_empty());

    let event = json!({
      "hook_event_name": "PostToolUse",
      "tool_name": "Read",
      "tool_input": {"file_path": "/repo/picture.png"},
      "tool_use_id": "toolu_06",
      "tool_response": {"type": "image", "file": {"filePath": "/repo/picture.png", "base64": "iVBOR".repeat(4_000)}}
    });
    let (result, output) = run_event(&home, &event);
    result.unwrap();
    assert!(output.is_empty());
    assert!(home.state().withheld.is_empty());
  }

  #[test]
  fn the_persisted_wrapper_text_matches_the_observed_rendering() {
    // The observed 154.2KB output: its 211-character saved path, its 2,000-character preview and
    // its 141-character shell-cwd note render to a 2,468-character model-visible tool result.
    // The observed output's saved path is 211 characters; its slug is synthetic here.
    let path = format!("/claude/projects/{}/tool-results/b5ddrnipe.txt", "x".repeat(167));
    assert_eq!(path.len(), 211);
    let wrapper = persisted_wrapper_chars(&path, Some(157_913));
    assert_eq!(wrapper + 2_000 + 141, 2_468);
    assert_eq!(persisted_size_text(157_913), "154.2KB");
    assert_eq!(persisted_size_text(36_791), "35.9KB");
    assert_eq!(persisted_size_text(115_815), "113.1KB");
    assert_eq!(persisted_size_text(2_000), "2KB");
  }

  #[test]
  fn path_forms_and_mixed_commands_match_section_4_2() {
    let temp_session = tempfile::tempdir().unwrap();
    let session_path = temp_session.path();
    let artifacts_dir = session_path.join("artifacts");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    let plan_file = artifacts_dir.join("plan_x.html");
    std::fs::write(&plan_file, "plan content").unwrap();
    let und_file = artifacts_dir.join("understanding_x.html");
    std::fs::write(&und_file, "understanding content").unwrap();
    let specs_dir = session_path.join("specs");
    std::fs::create_dir_all(&specs_dir).unwrap();

    let cwd_str = session_path.to_str().unwrap();

    // 1. Relative path `sed -n 1,9p artifacts/plan_x.html` (cwd is session dir) is exempt
    assert_eq!(
      bash_class("sed -n 1,9p artifacts/plan_x.html", Some(cwd_str)),
      Some("approval_object")
    );

    // 2. `cd /x/artifacts && cat plan_y.html` (cwd in other place) is exempt
    assert_eq!(
      bash_class("cd /x/artifacts && cat plan_y.html", Some("/other/cwd")),
      Some("approval_object")
    );

    // 3. `cat tmp/plan_v1.html` is not exempt (tmp is not artifacts/)
    assert_eq!(bash_class("cat tmp/plan_v1.html", Some(cwd_str)), None);

    // 4. `cat $d/report.md` is not exempt (unexpanded variable)
    assert_eq!(bash_class("cat $d/report.md", Some(cwd_str)), None);

    // 5. `cd /s/data/runs/r && cat report.md` is exempt
    assert_eq!(
      bash_class("cd /s/data/runs/r && cat report.md", Some(cwd_str)),
      Some("child_conclusion")
    );

    // 6. `wc -c artifacts/understanding_x.html; ls specs` (specs exists on disk) is not exempt
    assert_eq!(bash_class("wc -c artifacts/understanding_x.html; ls specs", Some(cwd_str)), None);

    // 7. `charliebot session conclusion --session s` is exempt
    assert_eq!(
      bash_class("charliebot session conclusion --session s", Some(cwd_str)),
      Some("child_conclusion")
    );

    // 8. A stdin-only filter narrows a conclusion read, which keeps its class.
    assert_eq!(
      bash_class("charliebot session conclusion --session s | head -c 3000", Some(cwd_str)),
      Some("child_conclusion")
    );

    // 9. `charliebot session conclusion --session s; cat events.jsonl` is not exempt
    assert_eq!(
      bash_class("charliebot session conclusion --session s; cat events.jsonl", Some(cwd_str)),
      None
    );

    // 10. `jq select(.type=="result")` is not exempt (old exemption deleted)
    assert_eq!(
      bash_class(
        r#"jq -r 'select(.type=="result") | .result' /home/sessions/s/data/runs/r/events.jsonl"#,
        Some(cwd_str)
      ),
      None
    );

    // 11. `charliebot session dialog --from user` is exempt
    assert_eq!(
      bash_class("charliebot session dialog --from user", Some(cwd_str)),
      Some("user_words")
    );
    assert_eq!(
      bash_class("charliebot session dialog s --from user | head -n 20", Some(cwd_str)),
      Some("user_words")
    );

    // 12. `charliebot session dialog --turns 5` is not exempt
    assert_eq!(bash_class("charliebot session dialog --turns 5", Some(cwd_str)), None);
  }

  #[test]
  fn a_command_that_reads_beyond_the_named_read_is_not_exempt() {
    let temp_session = tempfile::tempdir().unwrap();
    let session_path = temp_session.path();
    let artifacts_dir = session_path.join("artifacts");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    std::fs::write(artifacts_dir.join("plan_x.html"), "plan content").unwrap();
    let cwd_str = session_path.to_str().unwrap();

    // A background list, a substitution, a redirection in: each runs a second read beside the exempt one.
    assert_eq!(
      bash_class("charliebot session conclusion --session s & cat /abs/data/x.md", Some(cwd_str)),
      None
    );
    assert_eq!(
      bash_class("charliebot session conclusion --session \"$(cat /abs/x)\"", Some(cwd_str)),
      None
    );
    assert_eq!(
      bash_class(
        "charliebot session dialog --from user | head -c 100 </abs/events.jsonl",
        Some(cwd_str)
      ),
      None
    );
    // A run log named beside a decision read, a child report or a rule file is not exempt, glob or not.
    assert_eq!(
      bash_class("cat artifacts/plan_x.html; cat /abs/data/runs/*/events.jsonl", Some(cwd_str)),
      None
    );
    assert_eq!(
      bash_class(
        "cat /abs/data/runs/r/report.md; cat /abs/data/runs/r/events.jsonl",
        Some(cwd_str)
      ),
      None
    );
    assert_eq!(
      bash_class("cat /repo/CLAUDE.md; cat /abs/data/runs/r/agent.raw.ndjson", Some(cwd_str)),
      None
    );
    assert_eq!(bash_class("cat artifacts/plan_x.html; cat ev\"\"ents.jsonl", Some(cwd_str)), None);
    // The plain standalone form still exempts.
    assert_eq!(
      bash_class("charliebot session conclusion --session s", Some(cwd_str)),
      Some("child_conclusion")
    );
    assert_eq!(bash_class("cat artifacts/plan_x.html", Some(cwd_str)), Some("approval_object"));
  }

  /// The exemption of one Bash command, through the entry the hook calls.
  fn bash_exemption(command: &str) -> Option<String> {
    let input = json!({"command": command}).as_object().unwrap().clone();
    exempt_class("Bash", &input, None, &[])
  }

  /// A stream redirect is not a shell control: a standalone conclusion or dialog read keeps its exemption through
  /// `2>&1` and a redirect of either stream to a file. A background `&`, a pipe into anything but a stdin-only filter,
  /// and a substitution still count it.
  #[test]
  fn a_stream_redirect_keeps_a_standalone_read_exempt() {
    let exempt: [(&str, &str); 6] = [
      ("charliebot session conclusion --session s 2>&1", "child_conclusion"),
      ("charliebot session conclusion --session s > tmp/out.txt 2>&1", "child_conclusion"),
      ("charliebot session conclusion --session s 2>tmp/err.txt", "child_conclusion"),
      ("charliebot session conclusion --session s &>tmp/both.txt", "child_conclusion"),
      ("charliebot session conclusion --session s 2>&1 | head -c 3000", "child_conclusion"),
      ("charliebot session dialog --from user 2>&1", "user_words"),
    ];
    for (command, class) in exempt {
      assert_eq!(bash_exemption(command).as_deref(), Some(class), "{command}");
    }
    for command in [
      "charliebot session conclusion --session s 2>&1 & cat /abs/data/x.md",
      "charliebot session conclusion --session s 2>&1 && cat /abs/data/x.md",
      "charliebot session conclusion --session s 2>&1 || cat /abs/data/x.md",
      "charliebot session conclusion --session s 2>&1 | cat /abs/data/x.md",
      "charliebot session conclusion --session s 2>&1; cat /abs/data/x.md",
      "charliebot session conclusion --session \"$(cat /abs/x)\" 2>&1",
    ] {
      assert_eq!(bash_exemption(command), None, "{command}");
    }
  }

  /// An exemption that rests on a decision path holds only for a literal path. A glob or a `$` word beside the
  /// path leaves the read unexempt, for a Bash command of any class and for a Read.
  #[test]
  fn a_glob_or_dollar_word_beside_a_decision_path_is_not_exempt() {
    let temp_session = tempfile::tempdir().unwrap();
    let session_path = temp_session.path();
    std::fs::create_dir_all(session_path.join("artifacts")).unwrap();
    std::fs::write(session_path.join("artifacts").join("plan_x.html"), "plan content").unwrap();
    let cwd = session_path.to_str().unwrap();
    let bash = |command: &str| {
      let input = json!({"command": command}).as_object().unwrap().clone();
      exempt_class("Bash", &input, Some(cwd), &[])
    };
    assert_eq!(bash("cat artifacts/plan_x.html").as_deref(), Some("approval_object"));
    assert_eq!(bash("cat artifacts/plan_*.html"), None);
    assert_eq!(bash("cat \"$D/artifacts/plan_x.html\""), None);
    // A glob in a sed regex beside a literal decision path keeps the class the command has without the glob.
    assert_eq!(
      bash("sed 's/<[^>]*>//g' artifacts/plan_x.html").as_deref(),
      Some("approval_object")
    );
    // An unrelated `$NOTE` beside a literal decision path keeps the coordination class.
    assert_eq!(
      bash("charliebot plan amend --file artifacts/plan_x.html --note \"$NOTE\"").as_deref(),
      Some("status_decision")
    );
    let read = |file_path: &str| {
      let input = json!({"file_path": file_path}).as_object().unwrap().clone();
      exempt_class(READ_TOOL, &input, None, &[])
    };
    assert_eq!(read("/s/artifacts/plan_x.html").as_deref(), Some("approval_object"));
    assert_eq!(read("/s/artifacts/plan_*.html"), None);
    assert_eq!(read("/s/$D/artifacts/plan_x.html"), None);
  }

  #[test]
  fn replay_fixtures_match_table_in_section_4_2() {
    let temp_session = tempfile::tempdir().unwrap();
    let session_path = temp_session.path();
    let artifacts_dir = session_path.join("artifacts");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    let plan_02 = artifacts_dir.join("plan_02_v4.html");
    std::fs::write(&plan_02, "plan content").unwrap();
    let und_file = artifacts_dir.join("understanding_reset_aware_lb_v1.html");
    std::fs::write(&und_file, "understanding content").unwrap();

    let specs_dir = session_path.join("specs").join("v6");
    std::fs::create_dir_all(&specs_dir).unwrap();

    let cwd_str = session_path.to_str().unwrap();

    // R10: f3286173
    // `sed -n '249,269p;331,354p' artifacts/plan_02_v4.html | head -c 12000`
    let r10_cmd = "sed -n '249,269p;331,354p' artifacts/plan_02_v4.html | head -c 12000";
    assert_eq!(bash_class(r10_cmd, Some(cwd_str)), Some("approval_object"));

    // R55: 5d3fbd02 raw material
    let r55_cmd = "ls ~/scripts/20261109_quota_reset_replay/; wc -c ~/scripts/report.md; grep -n '^#' ~/scripts/report.md";
    assert_eq!(bash_class(r55_cmd, Some(cwd_str)), None);

    // 0ad72837: mixed command with existing specs/v6
    let cmd_0ad72837 = "wc -c artifacts/understanding_reset_aware_lb_v1.html; ls specs/v6; grep -c LESSONS LESSONS.md";
    assert_eq!(bash_class(cmd_0ad72837, Some(cwd_str)), None);

    // Full hook event execution for R10, R55, and 0ad72837
    let home = RunHome::new();

    // R10 passes because it is exempt (approval_object), at any size
    let (res, out) = run_event_with_flags(
      &home,
      &bash_event_with_cwd(r10_cmd, "x".repeat(4_610), cwd_str),
      false,
      true,
    );
    res.unwrap();
    assert!(out.is_empty(), "R10 is exempt and passes unwithheld");

    // R55: 1,487 characters are within the limit, so it passes
    let (res, out) = run_event_with_flags(
      &home,
      &bash_event_with_cwd(r55_cmd, "x".repeat(1_487), cwd_str),
      false,
      true,
    );
    res.unwrap();
    assert!(out.is_empty(), "R55 is within the limit and passes unwithheld");

    // 0ad72837: 12,001 characters are over the limit -> withheld
    let (res, out) = run_event_with_flags(
      &home,
      &bash_event_with_cwd(cmd_0ad72837, "x".repeat(OUTPUT_LIMIT_CHARS + 1), cwd_str),
      false,
      true,
    );
    res.unwrap();
    let decision = decision_of(&out);
    let replaced = decision["hookSpecificOutput"]["updatedToolOutput"]["stdout"].as_str().unwrap();
    assert_eq!(replaced, withhold_notice(OUTPUT_LIMIT_CHARS + 1, false, true));

    // Read tool with relative artifacts path
    let rel_read = read_event_with_cwd("artifacts/plan_x.html", &"x".repeat(20_000), cwd_str);
    let (res, out) = run_event_with_flags(&home, &rel_read, false, false);
    res.unwrap();
    assert!(out.is_empty(), "relative Read of approval object is exempt");
  }

  /// A CharlieBot write that is the only command of its call passes whole at any size: its output is the agent's own
  /// outcome, so the per-output limit does not withhold it.
  #[test]
  fn a_charliebot_write_passes_whole_at_any_size() {
    let home = RunHome::new();
    for command in ["charliebot web reply --file x", "charliebot web status set --file x"] {
      let (result, output) = run_event(&home, &bash_event(command, "r".repeat(20_000)));
      result.unwrap();
      assert!(output.is_empty(), "{command}");
    }
    assert!(home.state().withheld.is_empty());
  }

  /// A `session dialog` read is ordinary material: it passes within the limit and is withheld over it.
  #[test]
  fn a_session_dialog_read_is_withheld_only_over_the_limit() {
    let home = RunHome::new();
    let command = "charliebot session dialog --turns 2";
    let (result, output) = run_event(&home, &bash_event(command, "d".repeat(OUTPUT_LIMIT_CHARS)));
    result.unwrap();
    assert!(output.is_empty());
    let (result, output) =
      run_event(&home, &bash_event(command, "d".repeat(OUTPUT_LIMIT_CHARS + 1)));
    result.unwrap();
    let decision = decision_of(&output);
    let replaced = &decision["hookSpecificOutput"]["updatedToolOutput"];
    assert!(replaced["stdout"].as_str().unwrap().starts_with("Output withheld: 12001 characters"));
  }

  /// The Direct Work class of each CharlieBot call, by its parsed segments. A write verb run alone is `write_outcome`,
  /// and a coordination read keeps `status_decision`. A write that shares its call with another command, a quoted
  /// `charliebot` word, a subshell or a substitution does not take the class, and a heredoc body joins no segment.
  #[test]
  fn charliebot_calls_classify_by_their_parsed_segments() {
    let heredoc_reply = "charliebot web reply --file - <<'EOF'\n{\"now\": \"(x)\"}\nEOF";
    let cases: Vec<(&str, Option<&str>)> = vec![
      ("charliebot web reply --file x", Some("write_outcome")),
      ("charliebot web status set --file x", Some("write_outcome")),
      ("charliebot web status confirm", Some("write_outcome")),
      ("charliebot session send --session s --file x", Some("write_outcome")),
      ("charliebot session trigger --max-wait 600 --message done", Some("write_outcome")),
      ("charliebot session trigger cancel trig_1", Some("write_outcome")),
      ("charliebot delegate --spec task.md", Some("write_outcome")),
      ("CHARLIEBOT_SESSION_ID=s charliebot web reply --file x", Some("write_outcome")),
      ("charliebot web reply --file x 2>&1 >/dev/null", Some("write_outcome")),
      ("charliebot web reply --file x &", Some("write_outcome")),
      ("charliebot web reply --file \"$D/report.md\"", Some("write_outcome")),
      (heredoc_reply, Some("write_outcome")),
      ("charliebot web status set --file x; cat big.txt", None),
      ("charliebot web reply --file x | tail -3", None),
      ("charliebot web reply --file x && charliebot web status show", None),
      ("charliebot web reply --file x\ncat big.txt", None),
      ("charliebot web reply --file \"$(cat big.txt)\"", None),
      ("(charliebot web reply --file x)", None),
      ("charliebot web reply --message \"<<X\"\ncat big.txt", None),
      ("cat <<EOF\n(x)\nEOF\ncharliebot web reply --file x", None),
      ("echo \"charliebot web reply\"; cat big.txt", None),
      ("echo \"charliebot web reply\"", None),
      ("charliebot web status show", Some("status_decision")),
      ("charliebot taste query --domain app", Some("status_decision")),
      ("charliebot taste query --domain app; charliebot web status show", Some("status_decision")),
      ("charliebot web reply --help", Some("status_decision")),
      ("charliebot session tree --root s | head -5", Some("status_decision")),
      ("charliebot session dialog --turns 2", None),
      ("charliebot session dialog --from user", Some("user_words")),
      ("charliebot session conclusion --session s", Some("child_conclusion")),
    ];
    for (command, expected) in cases {
      assert_eq!(bash_exemption(command).as_deref(), expected, "{command}");
    }
  }
}
