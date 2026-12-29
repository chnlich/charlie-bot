//! The release scripts' helper verbs: `charliebot release-helper <name>`.
//!
//! `scripts/release/trial.sh` calls these verbs from the `charliebot` binary. `config-render` also serves the scripts
//! that need a `config.star` as YAML.
//! Each verb keeps its arguments and its exit code and its output format.
//! The script runs the `charliebot` of the release under test, so a release's checks and the server they check come
//! from one commit.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::exit;

use charliebot_agents::call_resolve::{self, RESOLVE_PATH};
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::cgroup::{
  SESSION_CGROUP_CREATED_EVENT, SESSION_CGROUP_PREFIX, SESSION_CGROUP_SWEEP_REMOVED_EVENT,
};
use charliebot_core::config;
use charliebot_core::config::CallClass;
use charliebot_core::config::source::{evaluate_config_text, read_config_document};
use charliebot_core::credentials::{self, CredentialValue};
use charliebot_core::event_types;
use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::logline::{self, Row};
use charliebot_core::paging;
use charliebot_core::repo_root::RepoRoot;
use charliebot_core::text_repr;
use charliebot_cron::seed::SCHEDULED_TASKS_KEY;
use charliebot_store::chat_events::{self, LineRule};
use charliebot_store::layout;
use charliebot_store::run_records::{self, RunDisplayState};
use serde_json::{Value, json};

use crate::commands::helper_shared::{exact_count, load_home_credentials, read_json};

mod serve_server;
mod xattr;

/// The verbs and the number of arguments each takes; `--help` prints the list.
const VERBS: &[(&str, &str)] = &[
  ("config-render", "FILE"),
  ("created-cgroups", "SERVER_LOG"),
  ("credential-key", "CREDENTIALS_PATH SECTION[.FIELD]"),
  ("disable-cron-tasks", "HOME REPO_ROOT"),
  ("endpoint-option", "HOME CALL_CLASS"),
  ("free-port", "MIN MAX"),
  ("redact-stdin", ""),
  ("run-page", "RUNS_PATH"),
  ("serve-on-free-port", "MIN MAX CONFIG_PATH SERVER [SERVER_ARGS...]"),
  ("self-test", ""),
  ("session-weights", "CONFIG_PATH"),
  ("stand-in-options", "CRON_DEFAULTS CONFIG_EXAMPLE"),
  ("sweep-check", "SERVER_LOG"),
  ("xattr", "PATH NAME"),
];

/// Dispatch `release-helper <name> [args...]`. The scripts redirect most output and read the exit code, so a failure
/// prints its message to stderr and exits 1, and `--help` exits 0 without touching anything.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let Some(name) = args.first().map(|argument| argument.to_string_lossy().into_owned()) else {
    print_usage();
    exit(0);
  };
  if name == "-h" || name == "--help" || name == "help" {
    print_usage();
    exit(0);
  }
  let rest: Vec<String> =
    args[1..].iter().map(|argument| argument.to_string_lossy().into_owned()).collect();
  match dispatch(&name, &rest) {
    Ok(code) => exit(code),
    Err(message) => {
      eprintln!("{message}");
      exit(1);
    }
  }
}

fn print_usage() {
  println!("usage: charliebot release-helper <name> [args...]");
  println!();
  for (name, arguments) in VERBS {
    if arguments.is_empty() {
      println!("  {name}");
    } else {
      println!("  {name} {arguments}");
    }
  }
}

fn dispatch(name: &str, args: &[String]) -> Result<i32, String> {
  match name {
    "config-render" => config_render(args),
    "created-cgroups" => created_cgroups(args),
    "credential-key" => credential_key(args),
    "disable-cron-tasks" => disable_cron_tasks(args),
    "endpoint-option" => endpoint_option(args),
    "free-port" => free_port(args),
    "redact-stdin" => redact_stdin(),
    "run-page" => run_page(args),
    "self-test" => self_test(args),
    "session-weights" => session_weights(args),
    "serve-on-free-port" => serve_server::serve_on_free_port(args),
    "stand-in-options" => stand_in_options(args),
    "sweep-check" => sweep_check(args),
    "xattr" => xattr::xattr_verb(args),
    other => Err(format!("unknown helper command: {other}")),
  }
}

/// The exact arguments of one verb, or the argument-count error.
fn arguments<'a, const N: usize>(args: &'a [String], name: &str) -> Result<[&'a str; N], String> {
  exact_count::<N, _>(args).ok_or_else(|| format!("{name}: wrong number of arguments"))
}

/// One JSON file's value. A failure prints `PATH: cause`, the text the verb prints for a file it cannot read or parse.
fn load_json(path: &str) -> Result<Value, String> {
  read_json(Path::new(path)).map_err(|error| format!("{path}: {}", error.root_cause()))
}

/// `value or ""`, as `str(...)`.
fn or_default(value: Option<&Value>) -> String {
  match value {
    Some(value) if text_repr::is_truthy(value) => text_repr::value_str(value),
    _ => String::new(),
  }
}

/// `str(run.get("state") or "")`.
fn run_state(run: &Value) -> String {
  or_default(run.get("state"))
}

/// A file's text with invalid UTF-8 replaced by replacement characters.
fn read_text_lossy(path: &str) -> Result<String, String> {
  let bytes = fs::read(path).map_err(|error| format!("{path}: {error}"))?;
  Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ---- the trial's checks ---------------------------------------------------------------------------------------------

/// Whether one page of a runs response holds a queued or running run, then that page's next cursor.
fn run_page_fields(value: &Value) -> Result<(bool, String), String> {
  let items =
    value.get("items").and_then(Value::as_array).ok_or("run response has no items list")?;
  let active = items
    .iter()
    .any(|item| RunDisplayState::parse(&run_state(item)).is_some_and(RunDisplayState::is_live));
  Ok((active, or_default(value.get(paging::NEXT_CURSOR))))
}

fn run_page(args: &[String]) -> Result<i32, String> {
  let [path] = arguments::<1>(args, "run-page")?;
  let (active, cursor) = run_page_fields(&load_json(path)?)?;
  println!("{}", i32::from(active));
  println!("{cursor}");
  Ok(0)
}

fn directory_entries(directory: &str) -> Result<Vec<PathBuf>, String> {
  let entries = fs::read_dir(directory).map_err(|error| format!("{directory}: {error}"))?;
  entries.map(|entry| entry.map(|entry| entry.path()).map_err(|error| error.to_string())).collect()
}

fn strings_in<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
  match value {
    Value::String(text) => found.push(text),
    Value::Array(items) => {
      for item in items {
        strings_in(item, found);
      }
    }
    Value::Object(members) => {
      for item in members.values() {
        strings_in(item, found);
      }
    }
    _ => {}
  }
}

fn timeout_error_line(text: &str) -> Option<String> {
  text
    .lines()
    .map(str::trim)
    .find(|line| line.contains("timed out after") && line.contains(GIT_PROGRAM))
    .map(str::to_string)
}

/// The chat event logs a delegation's error can be in: the manager's, then each session's, in name order.
fn chat_event_paths(sessions: &Path, manager_id: &str) -> Result<Vec<PathBuf>, String> {
  let mut paths = vec![layout::chat_events_path(&sessions.join(manager_id))];
  let mut own =
    if sessions.is_dir() { directory_entries(&sessions.to_string_lossy())? } else { Vec::new() };
  own.sort();
  paths.extend(own.iter().map(|directory| layout::chat_events_path(directory)));
  Ok(paths)
}

/// The first git timeout that a chat event log names, read lossily.
fn chat_timeout_text(path: &Path) -> Result<Option<String>, String> {
  let lines = chat_events::read_lines(path, LineRule::LossyLines)
    .map_err(|error| format!("{}: {error}", path.display()))?;
  for line in lines {
    let line = line.map_err(|error| format!("{}: {error}", path.display()))?;
    if !line.text.contains("timed out after") {
      continue;
    }
    if let Some(found) = event_timeout(&line.text, &line.decode()) {
      return Ok(Some(found));
    }
  }
  Ok(None)
}

/// The git timeout that one event line names: a line that does not parse is its own candidate, and a parsed line gives
/// each of its strings that names a timeout. The first candidate with a timeout line wins, joined and cut to 400 chars.
fn event_timeout(line: &str, parsed: &Result<Value, serde_json::Error>) -> Option<String> {
  let candidates: Vec<&str> = match parsed {
    Ok(value) => {
      let mut strings = Vec::new();
      strings_in(value, &mut strings);
      strings.into_iter().filter(|text| text.contains("timed out after")).collect()
    }
    Err(_) => vec![line],
  };
  candidates.into_iter().find_map(timeout_error_line).map(|found| {
    let joined = found.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(400).collect()
  })
}

/// The first git timeout the trial server reported for the delegation, as its sessions recorded it.
fn delegation_error_text(sessions: &Path, manager_id: &str) -> Result<Option<String>, String> {
  let chat_paths = chat_event_paths(sessions, manager_id)?;
  let mut nested = Vec::new();
  collect_named_files(sessions, run_records::RUN_EVENTS_NAME, &mut nested)?;
  nested.sort();

  let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
  for path in chat_paths {
    if !seen.insert(path.clone()) || !path.is_file() {
      continue;
    }
    if let Some(found) = chat_timeout_text(&path)? {
      return Ok(Some(found));
    }
  }
  for path in nested {
    if !seen.insert(path.clone()) || !path.is_file() {
      continue;
    }
    let lines = run_records::read_event_lines_lossy(&path)
      .map_err(|error| format!("{}: {error}", path.display()))?;
    for line in &lines {
      if !line.contains("timed out after") {
        continue;
      }
      if let Some(found) = event_timeout(line, &run_records::decode_event_line(line)) {
        return Ok(Some(found));
      }
    }
  }
  Ok(None)
}

fn collect_named_files(root: &Path, name: &str, found: &mut Vec<PathBuf>) -> Result<(), String> {
  if !root.is_dir() {
    return Ok(());
  }
  for entry in fs::read_dir(root).map_err(|error| format!("{}: {error}", root.display()))? {
    let path = entry.map_err(|error| error.to_string())?.path();
    if path.is_dir() {
      collect_named_files(&path, name, found)?;
    } else if path.file_name().is_some_and(|file_name| file_name == name) {
      found.push(path);
    }
  }
  Ok(())
}

/// The rows of a server log: each line `logline` reads, in file order. Other lines are skipped.
fn log_rows(path: &str) -> Result<Vec<Row>, String> {
  let text = fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
  Ok(text.lines().filter_map(logline::parse).collect())
}

fn created_cgroups(args: &[String]) -> Result<i32, String> {
  let [path] = arguments::<1>(args, "created-cgroups")?;
  for row in log_rows(path)? {
    if let Some(cgroup_path) = row.field("path")
      && row.event == SESSION_CGROUP_CREATED_EVENT
    {
      println!("{cgroup_path}");
    }
  }
  Ok(0)
}

// ---- the log check a release's stage scripts read ------------------------------------------------------------------

/// The names a `session_cgroup_sweep_removed` line removed, or `None` for any other line.
fn sweep_removed_names(line: &str) -> Result<Option<Vec<String>>, String> {
  let Some(row) = logline::parse(line) else { return Ok(None) };
  if row.event != SESSION_CGROUP_SWEEP_REMOVED_EVENT {
    return Ok(None);
  }
  // The server logs `names = ?removed`: the Debug text of the list, which a line holds as a quoted JSON array.
  let encoded = row.field("names").ok_or("the sweep line has no names")?;
  match serde_json::from_str::<Value>(encoded).map_err(|error| error.to_string())? {
    Value::Array(items) => Ok(Some(items.iter().map(text_repr::value_str).collect())),
    _ => Err("the sweep line's names are not a list".to_string()),
  }
}

/// The sweep removes every empty session cgroup of any home and nothing else, so a removed name outside the session
/// prefix is the foreign one that fails the check.
fn sweep_check(args: &[String]) -> Result<i32, String> {
  let [log] = arguments::<1>(args, "sweep-check")?;
  let text = read_text_lossy(log)?;
  let mut lines = 0;
  let mut removed = Vec::new();
  // Complete lines only: a line the server is still writing has no newline yet.
  let parts: Vec<&str> = text.split('\n').collect();
  for line in &parts[..parts.len().saturating_sub(1)] {
    if let Some(names) = sweep_removed_names(line)? {
      lines += 1;
      removed.extend(names);
    }
  }
  let mut foreign: Vec<String> =
    removed.iter().filter(|name| !name.starts_with(SESSION_CGROUP_PREFIX)).cloned().collect();
  let mut removed: Vec<String> = removed;
  foreign.sort();
  removed.sort();
  println!(
    "sweep_removed_lines={} removed={} foreign={}",
    lines,
    if removed.is_empty() { "none".to_string() } else { removed.join(",") },
    if foreign.is_empty() { "none".to_string() } else { foreign.join(",") }
  );
  Ok(if foreign.is_empty() { 0 } else { 1 })
}

// ---- the preflight reads --------------------------------------------------------------------------------------------

/// A YAML file as the JSON document the release verbs read.
fn yaml_document_json(path: &str) -> Result<Value, String> {
  let document = read_config_document(Path::new(path)).map_err(|error| error.to_string())?;
  config::yaml_to_json(&document)
}

/// Evaluates and checks the Starlark configuration FILE and prints its whole value as YAML, mappings and lists in the
/// file's order. It is how a home goes back to `config.yaml` and how two configurations are compared.
fn config_render(args: &[String]) -> Result<i32, String> {
  let [path] = arguments::<1>(args, "config-render")?;
  let text = fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
  let document = evaluate_config_text(Path::new(path), text).map_err(|error| error.to_string())?;
  print!("{}", serde_yaml::to_string(&document).map_err(|error| format!("{path}: {error}"))?);
  Ok(0)
}

/// The cpu and io session-weight switches of a live config, as the server reads them: an absent switch takes its
/// default. The trial copies both into its config.
fn session_weight_lines(config_path: &str) -> Result<[String; 2], String> {
  let (cpu, io) = config::session_weight_switches(&yaml_document_json(config_path)?)
    .map_err(|error| error.to_string())?;
  Ok([cpu.to_string(), io.to_string()])
}

fn session_weights(args: &[String]) -> Result<i32, String> {
  let [path] = arguments::<1>(args, "session-weights")?;
  for line in session_weight_lines(path)? {
    println!("{line}");
  }
  Ok(0)
}

/// The scheduled task whose step backends name the trial's stand-in options.
const STAND_IN_TASK: &str = "memory-curator";

/// The option records the trial's stand-ins copy: the step backends of `STAND_IN_TASK` in `cron_defaults`, in step
/// order, each as the record of the same id in `config_example`. A step backend that the example does not define fails.
fn stand_in_records(cron_defaults: &str, config_example: &str) -> Result<Vec<Value>, String> {
  let cron = yaml_document_json(cron_defaults)?;
  let example = yaml_document_json(config_example)?;
  let task = cron
    .get(SCHEDULED_TASKS_KEY)
    .and_then(Value::as_array)
    .and_then(|tasks| tasks.iter().find(|task| task["name"] == STAND_IN_TASK))
    .ok_or_else(|| format!("{cron_defaults} has no scheduled task named {STAND_IN_TASK}"))?;
  let mut ids: Vec<&str> = Vec::new();
  let steps = task["steps"].as_array().into_iter().flatten();
  for step in steps {
    if let Some(id) = step["backend"].as_str().filter(|id| !ids.contains(id)) {
      ids.push(id);
    }
  }
  if ids.is_empty() {
    return Err(format!("the {STAND_IN_TASK} task in {cron_defaults} names no step backend"));
  }
  let options: &[Value] = example[config::BACKENDS_KEY][config::BACKENDS_OPTIONS_KEY]
    .as_array()
    .map_or(&[], Vec::as_slice);
  ids
    .iter()
    .map(|id| {
      options.iter().find(|option| option["id"] == *id).cloned().ok_or_else(|| {
        format!("{config_example} has no option {id}, which the {STAND_IN_TASK} task in {cron_defaults} names")
      })
    })
    .collect()
}

/// `stand-in-options <cron-defaults> <config-example>`: the stand-in records as a YAML list, for the trial's config.
fn stand_in_options(args: &[String]) -> Result<i32, String> {
  let [cron_defaults, config_example] = arguments::<2>(args, "stand-in-options")?;
  let records = stand_in_records(cron_defaults, config_example)?;
  print!("{}", serde_yaml::to_string(&records).map_err(|error| error.to_string())?);
  Ok(0)
}

/// `disable-cron-tasks <home> <repo-root>`: seeds the repo's default cron tasks into the home, disables every cron task
/// file of the home, and prints the disabled names. The trial runs it before its server starts.
fn disable_cron_tasks(args: &[String]) -> Result<i32, String> {
  let [home, repo_root] = arguments::<2>(args, "disable-cron-tasks")?;
  let registry = charliebot_wiring::hooks().map_err(|error| error.to_string())?;
  let cfg = registry.load_config(Path::new(home)).map_err(|error| error.to_string())?;
  let repo = RepoRoot::new(Some(OsString::from(repo_root))).map_err(|error| error.to_string())?;
  for name in charliebot_cron::seed::disable_cron_tasks(&cfg, &repo)? {
    println!("{name}");
  }
  Ok(0)
}

/// `endpoint-option <home> <call-class>`: the resolve answer of the first member of the class's target whose record
/// names an `api_base`, printed as `{"option": ...}`. A serve trial runs a charlie-code endpoint, and the class's own
/// pick need not name one, so the trial reads this answer instead.
fn endpoint_option(args: &[String]) -> Result<i32, String> {
  let [home, class] = arguments::<2>(args, "endpoint-option")?;
  let class = CallClass::from_key(class).ok_or_else(|| {
    let keys = CallClass::ALL.map(CallClass::key).join(", ");
    format!("unknown call class '{class}'; the keys are {keys}")
  })?;
  let registry = charliebot_wiring::hooks().map_err(|error| error.to_string())?;
  let cfg = registry.load_config(Path::new(home)).map_err(|error| error.to_string())?;
  let (target, members) =
    call_resolve::call_target_members(&cfg, class).map_err(|error| error.to_string())?;
  let subject = format!("backends.calls.{} target '{target}'", class.key());
  let answer = first_endpoint_member(&subject, &members, |member| {
    client::post(RESOLVE_PATH, json!({ "backend": member }), None, &[])
      .map_err(|exit| cli_exit_message(&exit))
  })?;
  println!("{}", text_repr::json_dumps(&answer, &text_repr::DEFAULT_JSON));
  Ok(0)
}

/// The first resolve answer whose `option.api_base` is non-empty, checking members in order. If no member qualifies,
/// the error includes every resolve failure.
fn first_endpoint_member(
  subject: &str,
  members: &[String],
  mut resolve: impl FnMut(&str) -> Result<Value, String>,
) -> Result<Value, String> {
  let mut resolve_errors = Vec::new();
  for member in members {
    let answer = match resolve(member) {
      Ok(answer) => answer,
      Err(error) => {
        resolve_errors.push(format!("{member}: {error}"));
        continue;
      }
    };
    let api_base = answer
      .get("option")
      .and_then(|option| option.get(config::API_BASE_KEY))
      .and_then(Value::as_str);
    if api_base.is_some_and(|api_base| !api_base.is_empty()) {
      return Ok(answer);
    }
  }
  let failure =
    format!("{subject} has no member with an api_base; members: {}", members.join(", "));
  if resolve_errors.is_empty() {
    Err(failure)
  } else {
    Err(format!("{failure}; resolve errors: {}", resolve_errors.join("; ")))
  }
}

/// The message a failed internal-API call carries, for a helper that reports plain text. Keeps `hint` when present
/// so ended-run and version-skew hints survive the plain-text wrap.
fn cli_exit_message(exit: &CliExit) -> String {
  let Some(message) = exit.body.get("error").map(text_repr::value_str) else {
    return exit.body.to_string();
  };
  match exit.body.get("hint").and_then(Value::as_str) {
    Some(hint) => format!("{message}: {hint}"),
    None => message,
  }
}

/// `credentials.yaml`'s value under `SECTION.FIELD`, `FIELD` defaulting to `api_key`; `None` when the file has no
/// such key.
fn credential_value(credentials_path: &str, entry: &str) -> Result<Option<String>, String> {
  let home = Path::new(credentials_path)
    .parent()
    .ok_or_else(|| format!("{credentials_path} has no directory"))?;
  let credentials = load_home_credentials(home).map_err(|error| error.to_string())?;
  let (section, field) = entry.split_once('.').unwrap_or((entry, credentials::API_KEY_FIELD));
  let value = credentials.get(section, field).map_err(|error| error.to_string())?;
  Ok(value.map(CredentialValue::value_str))
}

fn credential_key(args: &[String]) -> Result<i32, String> {
  let [path, section] = arguments::<2>(args, "credential-key")?;
  match credential_value(path, section)? {
    Some(value) => {
      println!("{value}");
      Ok(0)
    }
    None => Ok(1),
  }
}

fn free_port(args: &[String]) -> Result<i32, String> {
  let [min, max] = arguments::<2>(args, "free-port")?;
  let min: u16 = min.parse().map_err(|error| format!("{min}: {error}"))?;
  let max: u16 = max.parse().map_err(|error| format!("{max}: {error}"))?;
  for port in min..=max {
    match TcpListener::bind(("127.0.0.1", port)) {
      Ok(listener) => {
        println!("{port}");
        drop(listener);
        return Ok(0);
      }
      Err(error) if error.kind() == ErrorKind::AddrInUse => {}
      Err(error) => return Err(format!("binding 127.0.0.1:{port}: {error}")),
    }
  }
  Ok(1)
}

// ---- the redaction of the trial's output (redact-stdin) -------------------------------------------------------------

/// Replaces every occurrence of `value`, and of its quoted form, with the redaction marker. An empty value is not a
/// pattern: a deployment whose endpoint needs no key has none to redact.
fn redact_value(text: &mut String, value: &str) {
  if value.is_empty() {
    return;
  }
  *text = text.replace(value, credentials::REDACTED);
  let characters: Vec<char> = value.chars().collect();
  if characters.len() >= 2
    && characters[0] == characters[characters.len() - 1]
    && (characters[0] == '"' || characters[0] == '\'')
  {
    let inner: String = characters[1..characters.len() - 1].iter().collect();
    if !inner.is_empty() {
      *text = text.replace(&inner, credentials::REDACTED);
    }
  }
}

fn redact_stdin() -> Result<i32, String> {
  let mut text = String::new();
  io::stdin().read_to_string(&mut text).map_err(|error| error.to_string())?;
  for name in ["TRIAL_REDACT_ACCESS_KEY", "TRIAL_REDACT_LIVE_KEY", "TRIAL_REDACT_BACKEND_KEY"] {
    redact_value(&mut text, &std::env::var(name).unwrap_or_default());
  }
  io::stdout().write_all(text.as_bytes()).map_err(|error| error.to_string())?;
  Ok(0)
}

// ---- the helpers' own checks ----------------------------------------------------------------------------------------

fn self_test(args: &[String]) -> Result<i32, String> {
  if !args.is_empty() {
    return Err("self-test: wrong number of arguments".to_string());
  }
  let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
  let sessions = directory.path();
  let session = sessions.join("manager");
  fs::create_dir_all(layout::data_dir(&session)).map_err(|error| error.to_string())?;
  let line = json!({"id": "report-1", "type": event_types::CHILD_REPORT, "outcome": "failed",
    "summary": "run run-a failed: git worktree add timed out after 0.3s for charliebot/task-x\nsee the worker log"});
  chat_events::append_event(&layout::chat_events_path(&session), &line)
    .map_err(|error| error.to_string())?;
  let reported = delegation_error_text(sessions, "manager")?;
  let wanted = "run run-a failed: git worktree add timed out after 0.3s for charliebot/task-x";
  if reported.as_deref() != Some(wanted) {
    return Err(format!("the delegation error was {reported:?}, want {wanted:?}"));
  }
  println!("PASS self-test delegation error reports the server's git timeout text");
  Ok(0)
}

#[cfg(test)]
mod tests {
  use charliebot_core::cgroup::SESSION_CGROUP_ENABLED_EVENT;
  use tempfile::TempDir;

  use super::*;

  fn temporary() -> TempDir {
    tempfile::tempdir().expect("a temporary directory")
  }

  /// The time of the fixture lines.
  const STAMP: &str = "2026-10-21 10:00:01.000Z";

  /// The location column of the cgroup events, from `crates/runtime/agents/src/transport/cgroup.rs`.
  const CGROUP_LOCATION: &str = "agents/transport/cgroup.rs:350";

  #[test]
  fn first_endpoint_member_takes_the_first_member_with_an_api_base() {
    let members = vec!["no-base".to_string(), "endpoint".to_string(), "later".to_string()];
    let mut asked = Vec::new();

    let answer = first_endpoint_member("backends.calls.probe target 'fast'", &members, |member| {
      asked.push(member.to_string());
      Ok(match member {
        "no-base" => json!({"option": {"id": "no-base"}}),
        other => json!({"option": {"id": other, "api_base": "https://endpoint.example/v1"}}),
      })
    })
    .unwrap();

    assert_eq!(asked, vec!["no-base".to_string(), "endpoint".to_string()]);
    assert_eq!(answer["option"]["id"], "endpoint");
  }

  #[test]
  fn first_endpoint_member_skips_members_whose_resolve_fails() {
    let members = vec!["first".to_string(), "second".to_string(), "third".to_string()];
    let mut asked = Vec::new();

    let answer = first_endpoint_member("target", &members, |member| {
      asked.push(member.to_string());
      match member {
        "first" => Err("quota_error".to_string()),
        "second" => Ok(json!({"member": member, "option": {"api_base": "non-empty"}})),
        other => Ok(json!({"member": other})),
      }
    })
    .unwrap();

    assert_eq!(asked, vec!["first".to_string(), "second".to_string()]);
    assert_eq!(answer["member"], "second");
  }

  #[test]
  fn first_endpoint_member_reports_every_resolve_error_when_no_member_has_an_api_base() {
    let members = vec!["a".to_string(), "b".to_string()];

    let error = first_endpoint_member("target", &members, |member| match member {
      "a" => Err("quota_error".to_string()),
      "b" => Err("connection refused".to_string()),
      _ => unreachable!(),
    })
    .unwrap_err();

    assert_eq!(
      error,
      "target has no member with an api_base; members: a, b; resolve errors: a: quota_error; b: connection refused"
    );
  }

  #[test]
  fn first_endpoint_member_names_the_target_and_its_members_when_none_names_an_api_base() {
    let members = vec!["a".to_string(), "b".to_string()];

    let error = first_endpoint_member("backends.calls.probe target 'fast'", &members, |member| {
      Ok(if member == "a" {
        json!({"option": {"id": member}})
      } else {
        json!({"option": {"id": member, "api_base": ""}})
      })
    })
    .unwrap_err();

    assert_eq!(
      error,
      "backends.calls.probe target 'fast' has no member with an api_base; members: a, b"
    );
  }

  #[test]
  fn cli_exit_message_keeps_hint_alongside_error() {
    let exit = CliExit::contract(
      json!({
        "error": "run token does not reference an active run",
        "code": "server_error",
        "effect": "none",
        "hint": "this process outlived its run",
      }),
      1,
    );
    assert_eq!(
      cli_exit_message(&exit),
      "run token does not reference an active run: this process outlived its run"
    );
  }

  #[test]
  fn the_sweep_line_is_read_from_text_and_json_logs() {
    // The server's `names = ?removed`: the Debug text of the list.
    let removed = format!("{:?}", ["charliebot-sess-aaaaaaaa", "charliebot-sess-bbbbbbbb"]);
    let text = logline::render(
      STAMP,
      "info",
      CGROUP_LOCATION,
      SESSION_CGROUP_SWEEP_REMOVED_EVENT,
      &[("count".to_string(), json!(2)), ("names".to_string(), json!(removed))],
    );
    assert_eq!(
      sweep_removed_names(&text).unwrap(),
      Some(vec!["charliebot-sess-aaaaaaaa".to_string(), "charliebot-sess-bbbbbbbb".to_string()])
    );
    let encoded =
      r#"{"event": "session_cgroup_sweep_removed", "names": "[\"charliebot-sess-cccccccc\"]"}"#;
    assert_eq!(
      sweep_removed_names(encoded).unwrap(),
      Some(vec!["charliebot-sess-cccccccc".to_string()])
    );
    let listed =
      r#"{"event": "session_cgroup_sweep_removed", "names": ["charliebot-sess-dddddddd"]}"#;
    assert_eq!(
      sweep_removed_names(listed).unwrap(),
      Some(vec!["charliebot-sess-dddddddd".to_string()])
    );
    assert_eq!(
      sweep_removed_names(&logline::render(STAMP, "info", CGROUP_LOCATION, "server_ready", &[]))
        .unwrap(),
      None
    );
  }

  #[test]
  fn a_text_log_line_splits_into_its_event_and_fields() {
    let directory = temporary();
    let path = directory.path().join("server.log");
    let enabled = logline::render(
      STAMP,
      "info",
      CGROUP_LOCATION,
      SESSION_CGROUP_ENABLED_EVENT,
      &[
        ("memory_max_mb".to_string(), json!(1024)),
        ("swap_max_mb".to_string(), json!(0)),
        ("tasks_max".to_string(), json!(256)),
      ],
    );
    let created = logline::render(
      STAMP,
      "info",
      CGROUP_LOCATION,
      SESSION_CGROUP_CREATED_EVENT,
      &[("path".to_string(), json!("/a/charliebot-sess-aaaaaaaa"))],
    );
    fs::write(&path, format!("{enabled}\n{created}\n")).unwrap();

    let rows = log_rows(&path.to_string_lossy()).unwrap();

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].event, SESSION_CGROUP_ENABLED_EVENT);
    assert_eq!(rows[0].field("memory_max_mb"), Some("1024"));
    assert_eq!(rows[0].field("tasks_max"), Some("256"));
    assert_eq!(rows[1].event, SESSION_CGROUP_CREATED_EVENT);
    assert_eq!(rows[1].field("path"), Some("/a/charliebot-sess-aaaaaaaa"));
  }

  #[test]
  fn a_json_log_line_carries_its_event_and_fields_without_level_or_timestamp() {
    let directory = temporary();
    let path = directory.path().join("server.log");
    fs::write(
      &path,
      "{\"event\": \"session_cgroup_created\", \"path\": \"/a/charliebot-sess-bbbbbbbb\", \"level\": \"info\", \
\"timestamp\": \"2026-10-21T10:00:02.000000Z\"}\n",
    )
    .unwrap();

    let rows = log_rows(&path.to_string_lossy()).unwrap();

    assert_eq!(rows[0].event, SESSION_CGROUP_CREATED_EVENT);
    assert_eq!(rows[0].field("path"), Some("/a/charliebot-sess-bbbbbbbb"));
    assert_eq!(rows[0].field("level"), None);
    assert_eq!(rows[0].field("timestamp"), None);
  }

  /// The session-weight lines carry the live switches, and an absent switch reads the server's default.
  #[test]
  fn the_session_weight_lines_carry_the_live_switches_and_an_absent_one_reads_its_default() {
    let directory = temporary();
    let config = directory.path().join("config.yaml");
    fs::write(&config, "server:\n  enable_session_io_weight: false\n").unwrap();

    assert_eq!(
      session_weight_lines(&config.to_string_lossy()).unwrap(),
      ["true".to_string(), "false".to_string()]
    );
  }

  #[test]
  fn an_empty_redaction_key_leaves_the_text_unchanged() {
    let mut text = "the endpoint and the request stayed as they were".to_string();

    redact_value(&mut text, "");

    assert_eq!(text, "the endpoint and the request stayed as they were");
  }

  #[test]
  fn the_credential_key_is_read_from_the_home_file() {
    let directory = temporary();
    let credentials = directory.path().join("credentials.yaml");
    fs::write(&credentials, "upstream:\n  api_key: k-1\n").unwrap();

    assert_eq!(
      credential_value(&credentials.to_string_lossy(), "upstream").unwrap(),
      Some("k-1".to_string())
    );
    assert_eq!(credential_value(&credentials.to_string_lossy(), "missing").unwrap(), None);
  }

  #[test]
  fn a_runs_page_is_active_only_while_a_run_is_queued_or_running() {
    let page = json!({"items": [{"state": "success"}, {"state": "running"}], "next_cursor": "c-2"});
    assert_eq!(run_page_fields(&page).unwrap(), (true, "c-2".to_string()));
    let last = json!({"items": [{"state": "success"}, {"state": ""}], "next_cursor": null});
    assert_eq!(run_page_fields(&last).unwrap(), (false, String::new()));
  }

  /// The stand-ins are the memory-curator's step backends in step order, each copied from the example config by id.
  #[test]
  fn the_stand_ins_copy_the_memory_curator_steps_records_from_the_example() {
    let dir = tempfile::tempdir().unwrap();
    let cron = dir.path().join("cron.yaml");
    let example = dir.path().join("example.yaml");
    fs::write(
      &cron,
      concat!(
        "scheduled_tasks:\n  - name: other\n    steps:\n      - backend: gamma\n",
        "  - name: memory-curator\n    steps:\n",
        "      - name: selector\n        backend: beta\n",
        "      - name: reviewer\n        backend: alpha\n        distinct_backend_from: selector\n",
        "      - name: again\n        backend: beta\n",
      ),
    )
    .unwrap();
    fs::write(
      &example,
      concat!(
        "backends:\n  options:\n",
        "    - id: alpha\n      type: cc-claude\n      model: model-alpha\n",
        "    - id: beta\n      type: cc-claude\n      model: model-beta\n      effort: xhigh\n",
        "    - id: gamma\n      type: cc-claude\n      model: model-gamma\n",
      ),
    )
    .unwrap();
    let records = stand_in_records(cron.to_str().unwrap(), example.to_str().unwrap()).unwrap();
    let ids: Vec<&str> = records.iter().map(|record| record["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["beta", "alpha"]);
    assert_eq!(records[0]["effort"], "xhigh");
    assert_eq!(records[1]["model"], "model-alpha");

    fs::write(&example, "backends:\n  options: []\n").unwrap();
    let error = stand_in_records(cron.to_str().unwrap(), example.to_str().unwrap()).unwrap_err();
    assert!(error.contains("beta"), "{error}");
  }

  /// The repository's own configs name stand-ins that the example config defines.
  #[test]
  fn the_default_memory_curator_names_stand_ins_the_example_config_defines() {
    let cron = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../configs/cron.default.yaml");
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../../configs/config.example.yaml");
    let records = stand_in_records(cron, example).unwrap();
    assert!(!records.is_empty());
    assert!(records.iter().all(|record| record["type"] == "cc-claude"), "{records:?}");
  }
}
