//! Refuses writes that bypass the store to a session's or a run's `metadata.json`, and to a run's pinned
//! `task_spec.md`: the file tools, `apply_patch`, shell redirects and file-writing commands, and embedded interpreter
//! scripts. Reads of the same files stay free, as do writes to every other path. The refusal names the guarded file and
//! its writers.

use std::collections::HashMap;
use std::path::PathBuf;

use charliebot_core::event_types;
use charliebot_core::home::charliebot_home_dir;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::paths;
use charliebot_core::ssh::SSH_PROGRAM;
use charliebot_store::run_records::RUN_TASK_SPEC_NAME;
use serde_json::Value;

use super::command::{self, SHELLS, base_name, nested_text};
use crate::commands::hook_io;
use crate::commands::shell_lexer::{self, Command};

mod for_loops;
mod location;
mod rule;
mod script;

use for_loops::{Bindings, Loops};
use location::{Dir, guarded_reason};
pub(super) use location::{Roots, normalize, resolve};
pub(super) use rule::WriteRule;

/// The refusal for a command the guard cannot read.
const UNREADABLE: &str =
  "scan-guard could not read this command well enough to check it for a guarded store write";

/// The file names whose embedded-script writes the guard analyses: a script that names none of them writes none.
const GUARDED_FILE_NAMES: &[&str] = &[METADATA_FILE_NAME, RUN_TASK_SPEC_NAME];

/// The metadata write guard's rule.
fn metadata_rule() -> WriteRule<'static> {
  WriteRule {
    judge: &guarded,
    probe: Some(GUARDED_FILE_NAMES),
    unreadable: UNREADABLE,
    for_loops: false,
  }
}

/// The refusal for a hook event under the metadata write rule, or `None` when the call writes nothing guarded.
pub(super) fn refusal(event: &Value) -> Result<Option<String>, String> {
  refusal_with(event, &metadata_rule())
}

/// `refusal` with `rule`'s judgment of each write target: the review write boundary reuses this traversal for its
/// own whitelist.
pub(super) fn refusal_with(event: &Value, rule: &WriteRule<'_>) -> Result<Option<String>, String> {
  let tool = event.get(event_types::TOOL_NAME).and_then(Value::as_str).unwrap_or("");
  let field = match tool {
    event_types::SHELL_TOOL | event_types::DEVIN_SHELL_TOOL | event_types::APPLY_PATCH_TOOL => {
      "command"
    }
    event_types::WRITE_TOOL
    | event_types::EDIT_TOOL
    | event_types::MULTI_EDIT_TOOL
    | event_types::DEVIN_WRITE_TOOL
    | event_types::DEVIN_EDIT_TOOL => event_types::TOOL_INPUT_FILE_PATH,
    event_types::NOTEBOOK_EDIT_TOOL => event_types::TOOL_INPUT_NOTEBOOK_PATH,
    _ => return Ok(None),
  };
  let input = event
    .pointer(&format!("/{}/{field}", event_types::TOOL_INPUT))
    .and_then(Value::as_str)
    .ok_or_else(|| format!("{tool} hook input must include a string tool_input.{field}"))?;
  let cwd = hook_io::event_cwd(event)?;
  let roots = process_roots()?;
  match tool {
    event_types::SHELL_TOOL | event_types::DEVIN_SHELL_TOOL => {
      bash(input, cwd.as_deref(), &roots, rule)
    }
    event_types::APPLY_PATCH_TOOL => patch(input, cwd.as_deref(), &roots, rule),
    _ => file(input, cwd.as_deref(), &roots, rule),
  }
}

/// The roots of this process.
pub(super) fn process_roots() -> Result<Roots, String> {
  Ok(Roots {
    home: paths::process_home()
      .map(PathBuf::from)
      .ok_or_else(|| "the process home is not set".to_string())?,
    store: charliebot_home_dir().map_err(|error| error.to_string())?,
  })
}

/// A file tool's `file_path`/`notebook_path`, or each path an `apply_patch` header names.
fn file(
  path: &str,
  cwd: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Result<Option<String>, String> {
  Ok(rule.judge(path, cwd, roots))
}

/// Each `*** Add/Update/Delete File:` and `*** Move to:` header path of an `apply_patch` body.
fn patch(
  input: &str,
  cwd: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Result<Option<String>, String> {
  for line in input.lines() {
    if let Some(path) =
      ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "]
        .into_iter()
        .find_map(|prefix| line.strip_prefix(prefix))
      && let Some(reason) = rule.judge(path, cwd, roots)
    {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// The Bash call's commands, each checked for a write `rule` refuses.
fn bash(
  command: &str,
  cwd: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Result<Option<String>, String> {
  let dir = cwd.map(str::to_string);
  match check_text(command, dir, roots, 0, rule) {
    Ok(reason) => Ok(reason),
    Err(error) => Ok(Some(unreadable_reason(rule.unreadable, command, &error))),
  }
}

/// The refusal for a command the guard cannot read: what stopped the read, and — when the text itself does not
/// lex — that bash refuses the command as well. A script sent to another host also gets the form that needs no
/// nested quotes.
pub(super) fn unreadable_reason(unreadable: &str, command: &str, error: &str) -> String {
  let mut reason = format!("{unreadable}. {error}");
  if !reason.ends_with('.') {
    reason.push('.');
  }
  if shell_lexer::commands(command).is_err() {
    reason.push_str(" Bash would refuse the command as well.");
  }
  if sends_script(command) {
    reason.push_str(
      " For a script sent to another host, `ssh <host> bash -s < <file>` or `scp` of the file needs no nested \
       quotes.",
    );
  }
  reason
}

/// Whether `command` runs a script on another host: an `ssh` call, found in the lexed commands when the text reads,
/// else in a word scan that still finds `ssh` inside the unclosed quotes that made the text unreadable.
fn sends_script(command: &str) -> bool {
  if let Ok(commands) = shell_lexer::commands(command) {
    return commands.iter().any(|command| {
      command::unwrap(&command.words).is_ok_and(|invocation| {
        invocation.argv.first().is_some_and(|word| base_name(word) == SSH_PROGRAM)
      })
    });
  }
  command
    .split(|character: char| {
      !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.' | '/' | ':'))
    })
    .any(|word| !word.is_empty() && base_name(word) == SSH_PROGRAM)
}

/// Every simple command of `text`, with `cd` tracked per scope. `Err` when the text does not lex.
fn check_text(
  text: &str,
  dir: Dir,
  roots: &Roots,
  depth: usize,
  rule: &WriteRule<'_>,
) -> Result<Option<String>, String> {
  let commands = shell_lexer::commands(text)?;
  let mut directories: HashMap<Vec<usize>, Dir> = HashMap::from([(Vec::new(), dir)]);
  let loops = Loops::new(text, &commands, rule.for_loops);
  for (index, command) in commands.iter().enumerate() {
    for depth_index in 1..=command.scope.len() {
      let prefix = command.scope[..depth_index].to_vec();
      if !directories.contains_key(&prefix) {
        let parent = directories.get(&command.scope[..depth_index - 1]).cloned().unwrap_or(None);
        directories.insert(prefix, parent);
      }
    }
    let dir = directories.get_mut(&command.scope).expect("the scope directory exists");
    if let Some(reason) = check_command(command, dir, roots, depth, rule, loops.at(index))? {
      return Ok(Some(reason));
    }
  }
  Ok(None)
}

/// One simple command: its redirects, a `cd` it records, the file-writing commands it runs, the shell text it nests,
/// and the script an interpreter runs.
fn check_command(
  command: &Command,
  dir: &mut Dir,
  roots: &Roots,
  depth: usize,
  rule: &WriteRule<'_>,
  bindings: Option<&Bindings>,
) -> Result<Option<String>, String> {
  let invocation = command::unwrap(&command.words)?;
  let mut command_dir = dir.clone();
  for target in &invocation.chdir {
    command_dir = cd_target(Some(target), command_dir.as_deref(), roots);
  }
  // A rule that reads loop variables judges each write target once per item combination; nested texts and
  // embedded scripts keep `rule`, since their own loops are read in their own texts.
  let expanded_judge;
  let expanded_rule;
  let direct = match (rule.for_loops, bindings) {
    (true, Some(bindings)) => {
      expanded_judge =
        for_loops::expanded_judge(rule.judge, bindings, paths::display(&roots.store));
      expanded_rule = WriteRule {
        judge: &*expanded_judge,
        probe: rule.probe,
        unreadable: rule.unreadable,
        for_loops: rule.for_loops,
      };
      &expanded_rule
    }
    _ => rule,
  };
  for redirect in &command.redirects {
    if redirect.operator.contains('>')
      && !fd_duplicate(&redirect.operator, &redirect.target)
      && let Some(reason) = direct.judge(&redirect.target, command_dir.as_deref(), roots)
    {
      return Ok(Some(reason));
    }
  }
  let Some(first) = invocation.argv.first() else {
    return Ok(None);
  };
  let name = base_name(first);
  if name == "cd" {
    *dir = cd_target(invocation.argv.get(1).map(String::as_str), dir.as_deref(), roots);
    return Ok(None);
  }
  // `cp`, `mv`, `install` and `ln` take a source's base name before the judge expands it, so an item that holds `/`
  // stays unread for them.
  let slashed =
    bindings.is_some_and(|names| names.values().flatten().any(|item| item.contains('/')));
  let file_rule =
    if slashed && matches!(name, "cp" | "mv" | "install" | "ln") { rule } else { direct };
  if let Some(reason) = file_command(&invocation.argv, command_dir.as_deref(), roots, file_rule) {
    return Ok(Some(reason));
  }
  if let Some(script_text) = script::script_text(&invocation.argv, command.stdin.as_deref()) {
    let check_shell = |text: &str, dir: Option<&str>, roots: &Roots, depth: usize| {
      check_text(text, dir.map(str::to_string), roots, depth, rule).ok().flatten()
    };
    if let Some(reason) = script::check(
      &script_text,
      &invocation.argv,
      command_dir.clone(),
      roots,
      depth,
      rule,
      &check_shell,
    ) {
      return Ok(Some(reason));
    }
  }
  if let Some(text) = nested_text(&invocation.argv) {
    return check_text(&text, command_dir, roots, depth + 1, rule);
  }
  if SHELLS.contains(&name)
    && command.stdin.is_some()
    && script::shell_reads_stdin(&invocation.argv)
    && let Some(reason) =
      check_text(command.stdin.as_deref().unwrap_or_default(), command_dir, roots, depth + 1, rule)?
  {
    return Ok(Some(reason));
  }
  Ok(None)
}

/// Whether a redirect duplicates a descriptor rather than naming a file: `>&1`, `>&-`, `2>&1`. The `>&` operator with
/// a digit or `-` target is the duplication form; `> 1` still names a file called `1`.
fn fd_duplicate(operator: &str, target: &str) -> bool {
  operator.ends_with('&')
    && (target == "-" || (!target.is_empty() && target.bytes().all(|byte| byte.is_ascii_digit())))
}

/// The directory a `cd` target selects: the home for a bare `cd`, the current directory for `cd -`, and the resolved
/// target otherwise. `None` when the target names no known path.
fn cd_target(target: Option<&str>, dir: Option<&str>, roots: &Roots) -> Dir {
  match target {
    None => Some(paths::display(&roots.home)),
    Some("-") => dir.map(str::to_string),
    Some(target) => resolve(target, dir, roots),
  }
}

/// The reason a path argument writes a guarded file, or `None`.
fn guarded(path: &str, dir: Option<&str>, roots: &Roots) -> Option<String> {
  let resolved = resolve(path, dir, roots)?;
  guarded_reason(&resolved, roots).map(|reason| format!("{reason}: {resolved}"))
}

/// The non-option operands of `argv` from index 1 on: `--` ends options, and each word in `arg_options` consumes the
/// next word as its value.
fn operands(argv: &[String], arg_options: &[&str]) -> Vec<String> {
  let mut out = Vec::new();
  let mut index = 1;
  let mut options = true;
  while let Some(arg) = argv.get(index) {
    if options && arg == "--" {
      options = false;
    } else if options && arg.starts_with('-') && arg != "-" {
      if arg_options.contains(&arg.as_str()) {
        index += 1;
      }
    } else {
      out.push(arg.clone());
    }
    index += 1;
  }
  out
}

/// The reason `argv`'s file-writing form earns under `rule`, or `None`.
fn file_command(
  argv: &[String],
  dir: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Option<String> {
  let name = base_name(argv.first()?);
  match name {
    "tee" => operands(argv, &[]).into_iter().find_map(|file| rule.judge(&file, dir, roots)),
    "cp" | "mv" | "install" | "ln" => copy_move(argv, dir, roots, rule),
    "rm" | "unlink" | "sponge" => {
      operands(argv, &[]).into_iter().find_map(|file| rule.judge(&file, dir, roots))
    }
    "touch" => operands(argv, &["-d", "--date", "-r", "--reference", "-t", "--time"])
      .into_iter()
      .find_map(|file| rule.judge(&file, dir, roots)),
    "mkdir" => operands(argv, &["-m", "--mode"])
      .into_iter()
      .find_map(|target| rule.judge(&target, dir, roots)),
    "rmdir" => operands(argv, &[]).into_iter().find_map(|target| rule.judge(&target, dir, roots)),
    "truncate" => {
      operands(argv, &["-s", "--size", "-r", "--reference", "-o", "--io-blocks", "--block-size"])
        .into_iter()
        .find_map(|file| rule.judge(&file, dir, roots))
    }
    "dd" => argv
      .iter()
      .skip(1)
      .filter_map(|word| word.strip_prefix("of="))
      .find_map(|file| rule.judge(file, dir, roots)),
    "sed" => sed_in_place(argv, dir, roots, rule),
    "awk" | "gawk" => awk_in_place(argv, dir, roots, rule),
    "perl" | "ruby" => in_place_edit(argv, dir, roots, rule),
    _ => None,
  }
}

/// `cp`/`mv`/`install`/`ln`: the destination operand, or each source under `-t DIR`. A directory destination joins
/// each source's basename, so `cp x/metadata.json <session-dir>/` is caught as well as a literal file destination.
fn copy_move(
  argv: &[String],
  dir: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Option<String> {
  let mut target_dir = None;
  let mut rest = Vec::new();
  let mut index = 1;
  while let Some(arg) = argv.get(index) {
    if let Some(value) = arg.strip_prefix("--target-directory=") {
      target_dir = Some(value.to_string());
    } else if arg == "-t" || arg == "--target-directory" {
      target_dir = argv.get(index + 1).cloned();
      index += 1;
    } else if !arg.starts_with('-') || arg == "-" {
      rest.push(arg.clone());
    }
    index += 1;
  }
  if name_is(argv, "install")
    && argv
      .iter()
      .skip(1)
      .any(|arg| arg == "-d" || (arg.starts_with("-d") && !arg.starts_with("--")))
  {
    // `install -d` treats every operand as a directory to create.
    return rest.iter().find_map(|operand| rule.judge(operand, dir, roots));
  }
  if name_is(argv, "ln") && target_dir.is_none() && rest.len() == 1 {
    // `ln TARGET` alone links TARGET's basename into the current directory.
    return rule.judge(&format!("{}/{}", dir?, base_name(&rest[0])), dir, roots);
  }
  if name_is(argv, "mv") {
    // `mv` removes each source it moves, so a source is a write target the same as the destination. `cp`, `install`
    // and `ln` only read theirs.
    let sources: &[String] = match target_dir {
      Some(_) => &rest,
      None => &rest[..rest.len().saturating_sub(1)],
    };
    if let Some(reason) = sources.iter().find_map(|source| rule.judge(source, dir, roots)) {
      return Some(reason);
    }
  }
  if let Some(target) = target_dir {
    return rest.iter().find_map(|source| {
      let joined = format!("{}/{}", target.trim_end_matches('/'), base_name(source));
      rule.judge(&joined, dir, roots)
    });
  }
  let (destination, sources) = rest.split_last()?;
  if sources.len() > 1 || destination.ends_with('/') {
    sources.iter().find_map(|source| {
      let joined = format!("{}/{}", destination.trim_end_matches('/'), base_name(source));
      rule.judge(&joined, dir, roots)
    })
  } else {
    rule.judge(destination, dir, roots)
  }
}

fn name_is(argv: &[String], name: &str) -> bool {
  argv.first().is_some_and(|word| base_name(word) == name)
}

/// `sed -i`/`--in-place`: the script is the first operand unless `-e`/`-f` gave it, and the rest are files.
fn sed_in_place(
  argv: &[String],
  dir: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Option<String> {
  let in_place = argv.iter().skip(1).any(|arg| {
    arg == "-i" || arg.starts_with("-i") && !arg.starts_with("--") || arg.starts_with("--in-place")
  });
  if !in_place {
    return None;
  }
  let args = operands(argv, &["-e", "--expression", "-f", "--file", "-l", "--line-length"]);
  let files: &[String] = if argv.iter().skip(1).any(|arg| {
    arg == "-e" || arg == "-f" || arg.starts_with("--expression") || arg.starts_with("--file")
  }) {
    &args
  } else {
    args.get(1..).unwrap_or(&[])
  };
  files.iter().find_map(|file| rule.judge(file, dir, roots))
}

/// `awk -i inplace` (gawk's in-place extension): the program is the first operand and the rest are files.
fn awk_in_place(
  argv: &[String],
  dir: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Option<String> {
  let in_place = argv.iter().skip(1).any(|arg| {
    arg == "-i"
      && argv
        .get(argv.iter().position(|a| a == arg).unwrap_or(1) + 1)
        .is_some_and(|v| v == "inplace")
      || arg.starts_with("-iinplace")
      || arg.starts_with("--inplace")
  });
  if !in_place {
    return None;
  }
  let args = operands(argv, &["-f", "--file", "-v", "--assign", "-d", "--dump-variables"]);
  args.get(1..).unwrap_or(&[]).iter().find_map(|file| rule.judge(file, dir, roots))
}

/// `perl -i`/`ruby -i` in-place editing: every operand is an edited file.
fn in_place_edit(
  argv: &[String],
  dir: Option<&str>,
  roots: &Roots,
  rule: &WriteRule<'_>,
) -> Option<String> {
  let in_place = argv
    .iter()
    .skip(1)
    .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('i'));
  if !in_place {
    return None;
  }
  let args = operands(argv, &["-e", "-E", "-r", "-I", "-M", "-m"]);
  // With `-e`/`-E` the program is an option value, so every operand is a file; without one the first operand is the
  // script.
  let files: &[String] = if argv
    .iter()
    .skip(1)
    .any(|arg| arg == "-e" || arg == "-E" || arg.starts_with("-e") || arg.starts_with("-E"))
  {
    &args
  } else {
    args.get(1..).unwrap_or(&[])
  };
  files.iter().find_map(|file| rule.judge(file, dir, roots))
}

#[cfg(test)]
pub(super) mod tests {
  use std::path::PathBuf;

  use serde_json::json;

  use super::*;

  const HOME_DIR: &str = "/home/u";
  const STORE: &str = "/home/u/.charliebot";
  const SESSION_META: &str = "/home/u/.charliebot/sessions/s1/metadata.json";
  const RUN_META: &str = "/home/u/.charliebot/sessions/s1/data/runs/r1/metadata.json";

  fn roots() -> Roots {
    Roots { home: PathBuf::from(HOME_DIR), store: PathBuf::from(STORE) }
  }

  /// The refusal one Bash command earns, or `None`.
  fn bash(command: &str) -> Option<String> {
    super::bash(command, Some("/work"), &roots(), &metadata_rule()).ok().flatten()
  }

  /// The refusal one file-tool `file_path` earns, or `None`.
  fn file(path: &str) -> Option<String> {
    super::file(path, Some("/work"), &roots(), &metadata_rule()).ok().flatten()
  }

  /// The refusal an `apply_patch` body earns, or `None`.
  fn patch(body: &str) -> Option<String> {
    super::patch(body, Some("/work"), &roots(), &metadata_rule()).ok().flatten()
  }

  /// The store `refusal` resolves: the process's real CharlieBot home.
  pub(crate) fn real_store() -> String {
    charliebot_core::home::charliebot_home_dir()
      .expect("the store home resolves")
      .display()
      .to_string()
  }

  /// The hook-level refusal for one tool event, resolved against the real store.
  fn event(tool: &str, field: &str, input: &str) -> Option<String> {
    let event = json!({"tool_name": tool, "tool_input": {field: input}, "cwd": "/work"});
    refusal(&event).ok().flatten()
  }

  #[test]
  fn a_runs_pinned_task_spec_is_guarded_and_its_neighbours_are_not() {
    let task_spec = format!("{STORE}/sessions/s1/data/runs/r1/task_spec.md");
    assert!(file(&task_spec).is_some_and(|reason| reason.contains("task_spec.md")));
    assert!(bash(&format!("echo x > {task_spec}")).is_some());
    assert!(bash(&format!("tee {task_spec}")).is_some());
    assert!(bash(&format!("python3 -c \"open('{task_spec}', 'w').write('x')\"")).is_some());
    assert!(bash(&format!("cat {task_spec}")).is_none());
    assert!(file(&format!("{STORE}/sessions/s1/data/runs/r1/notes.md")).is_none());
    assert!(file("/work/task_spec.md").is_none());
  }

  #[test]
  fn file_tools_deny_session_and_run_metadata() {
    let store = real_store();
    let session_meta = format!("{store}/sessions/s1/metadata.json");
    let run_meta = format!("{store}/sessions/s1/data/runs/r1/metadata.json");
    for tool in ["Write", "Edit", "MultiEdit"] {
      for path in [&session_meta, &run_meta] {
        assert!(event(tool, "file_path", path).is_some(), "{tool} {path}");
      }
    }
    assert!(event("NotebookEdit", "notebook_path", &session_meta).is_some());
    // Relative to the hook's cwd.
    let cwd_store = json!({"tool_name": "Write", "tool_input": {"file_path": "sessions/s1/metadata.json"}, "cwd": store});
    assert!(refusal(&cwd_store).ok().flatten().is_some());
    for path in [
      "~/.charliebot/sessions/s1/metadata.json",
      "$HOME/.charliebot/sessions/s1/metadata.json",
      "${HOME}/.charliebot/sessions/s1/metadata.json",
      "$CHARLIEBOT_HOME/sessions/s1/metadata.json",
      "${CHARLIEBOT_HOME}/sessions/s1/data/runs/r1/metadata.json",
    ] {
      assert!(file(path).is_some(), "{path}");
    }
  }

  #[test]
  fn file_tools_allow_every_other_path() {
    for path in [
      "/repo/metadata.json",
      "/work/metadata.json",
      "/work/task_spec.md",
      "/work/memo.md",
      &format!("{STORE}/sessions/s1/memo.md"),
      &format!("{STORE}/sessions/s1/artifacts/metadata.json"),
      &format!("{STORE}/sessions/s1/data/metadata.json"),
      &format!("{STORE}/sessions/s1/data/runs/r1/metadata.json.bak"),
      &format!("{STORE}/config.toml"),
    ] {
      assert!(file(path).is_none(), "{path}");
    }
    // Reads of the guarded file are not this guard's concern.
    assert!(
      event("Read", "file_path", &format!("{}/sessions/s1/metadata.json", real_store())).is_none()
    );
  }

  #[test]
  fn apply_patch_denies_guarded_targets() {
    for header in ["*** Add File: ", "*** Update File: ", "*** Delete File: "] {
      let body = format!("*** Begin Patch\n{header}{SESSION_META}\n+x\n*** End Patch");
      assert!(patch(&body).is_some(), "{header}");
    }
    let body = format!(
      "*** Begin Patch\n*** Update File: /tmp/old\n*** Move to: {RUN_META}\n@@\n-a\n+b\n*** End Patch"
    );
    assert!(patch(&body).is_some());
    // A relative target resolves against the event's cwd.
    let store = real_store();
    let cwd_store = json!({"tool_name": "apply_patch", "tool_input": {"command": "*** Begin Patch\n*** Add File: sessions/s1/metadata.json\n+x\n*** End Patch"}, "cwd": store});
    assert!(refusal(&cwd_store).ok().flatten().is_some());
    let benign = "*** Begin Patch\n*** Add File: memo.md\n+x\n*** End Patch";
    assert!(patch(benign).is_none());
    let benign = format!(
      "*** Begin Patch\n*** Add File: {STORE}/sessions/s1/artifacts/metadata.json\n+x\n*** End Patch"
    );
    assert!(patch(&benign).is_none());
  }

  #[test]
  fn bash_redirects_deny_guarded_targets() {
    for command in [
      format!("echo x > {SESSION_META}"),
      format!("echo x >> {SESSION_META}"),
      format!("echo x 2> {RUN_META}"),
      format!("echo x &> {SESSION_META}"),
      format!("echo x > {}", SESSION_META.replace("metadata.json", "./metadata.json")),
      "cd /home/u/.charliebot/sessions/s1 && echo x > metadata.json".to_string(),
      "cd /home/u/.charliebot/sessions/s1; echo x > ../s1/metadata.json".to_string(),
      "echo x > ~/.charliebot/sessions/s1/metadata.json".to_string(),
      "echo x > $HOME/.charliebot/sessions/s1/metadata.json".to_string(),
      "echo x > ${CHARLIEBOT_HOME}/sessions/s1/metadata.json".to_string(),
      format!("printf x | tee {SESSION_META}"),
      format!("cat /dev/null > {RUN_META}"),
    ] {
      assert!(bash(&command).is_some(), "{command}");
    }
  }

  #[test]
  fn bash_writes_in_a_substitution_between_expansion_quotes_deny() {
    // Bash runs the `$(...)` between the `'` of an unquoted expansion, so the write it runs is refused.
    assert!(bash(&format!("echo ${{x:-'$(echo y > {SESSION_META})'}}")).is_some());
    assert!(bash(&format!("echo $(( 1 + '$(echo y > {SESSION_META})' ))")).is_some());
  }

  #[test]
  fn bash_allows_reads_and_other_writes() {
    for command in [
      format!("cat {SESSION_META}"),
      format!("python3 -c \"print(open('{SESSION_META}').read())\""),
      format!("jq . {RUN_META}"),
      format!("echo x > {STORE}/sessions/s1/memo.md"),
      format!("echo x > {STORE}/sessions/s1/artifacts/metadata.json"),
      "echo x > /repo/metadata.json".to_string(),
      "echo 'metadata.json'".to_string(),
      "ls /home/u/.charliebot/sessions/s1/".to_string(),
    ] {
      assert!(bash(&command).is_none(), "{command}");
    }
  }

  #[test]
  fn bash_file_commands_deny_guarded_targets() {
    for command in [
      format!("cp /tmp/x {SESSION_META}"),
      format!("mv /tmp/x {SESSION_META}"),
      format!("install /tmp/x {SESSION_META}"),
      format!("cp /tmp/metadata.json {STORE}/sessions/s1/"),
      format!("rm {SESSION_META}"),
      format!("rm -f {RUN_META} {STORE}/sessions/s1/memo.md"),
      format!("truncate -s 0 {SESSION_META}"),
      format!("dd if=/dev/null of={SESSION_META}"),
      format!("sed -i s/a/b/ {SESSION_META}"),
      format!("sed -i -e s/a/b/ {RUN_META}"),
      format!("sed --in-place s/a/b/ {SESSION_META}"),
      format!("awk -i inplace '{{print}}' {SESSION_META}"),
      format!("perl -i -pe s/a/b/ {SESSION_META}"),
      format!("ruby -i -pe s/a/b/ {SESSION_META}"),
      "sudo tee /home/u/.charliebot/sessions/s1/metadata.json".to_string(),
      "env FOO=1 cp /tmp/x /home/u/.charliebot/sessions/s1/metadata.json".to_string(),
    ] {
      assert!(bash(&command).is_some(), "{command}");
    }
    for command in [
      format!("sed s/a/b/ {SESSION_META} > /tmp/out"),
      format!("cp {SESSION_META} /tmp/x"),
      format!("cat {SESSION_META} | wc -c"),
      "rm /tmp/metadata.json".to_string(),
    ] {
      assert!(bash(&command).is_none(), "{command}");
    }
  }

  #[test]
  fn bash_embedded_scripts_deny_guarded_writes() {
    for command in [
      format!("python3 -c \"open('{SESSION_META}','w').write('x')\""),
      format!("python3 -c \"p='{SESSION_META}'; open(p,'w')\""),
      format!("python3 -c \"import os; os.replace('/tmp/x','{SESSION_META}')\""),
      format!("python3 -c \"import os; os.remove('{RUN_META}')\""),
      format!("python3 -c \"import json; json.dump({{}}, open('{SESSION_META}','w'))\""),
      format!(
        "python3 -c \"from pathlib import Path; (Path('{STORE}/sessions/s1') / 'metadata.json').write_text('x')\""
      ),
      format!(
        "python3 -c \"p = Path('{STORE}/sessions/s1') / 'metadata.json'; p.write_text('x')\""
      ),
      format!("python3 -c \"open(os.path.join('{STORE}','sessions','s1','metadata.json'),'w')\""),
      "python3 - <<'EOF'\nopen('/home/u/.charliebot/sessions/s1/metadata.json','w')\nEOF"
        .to_string(),
      format!("python3 -c \"import os; os.system('echo x > {SESSION_META}')\""),
      format!("node -e \"require('fs').writeFileSync('{SESSION_META}','x')\""),
      format!("node -e \"fs.writeFileSync('{RUN_META}','x')\""),
      "bash -c 'echo x > /home/u/.charliebot/sessions/s1/metadata.json'".to_string(),
      "sh <<'EOF'\necho x > /home/u/.charliebot/sessions/s1/metadata.json\nEOF".to_string(),
    ] {
      assert!(bash(&command).is_some(), "{command}");
    }
    for command in [
      format!("python3 -c \"print(open('{SESSION_META}').read())\""),
      format!("python3 -c \"import json; json.load(open('{RUN_META}'))\""),
      "python3 /tmp/script.py".to_string(),
      format!("python3 -m json.tool {SESSION_META}"),
      format!("node -e \"console.log(require('fs').readFileSync('{SESSION_META}'))\""),
      "node /tmp/script.js".to_string(),
    ] {
      assert!(bash(&command).is_none(), "{command}");
    }
  }

  #[test]
  fn unreadable_commands_are_refused() {
    assert!(bash("echo 'unclosed").is_some());
  }

  #[test]
  fn an_unreadable_refusal_names_what_the_lexer_could_not_read() {
    let reason = bash("echo 'unclosed").unwrap();
    assert!(reason.starts_with(UNREADABLE), "{reason}");
    assert!(reason.contains("single quote"), "{reason}");
    assert!(reason.contains("Bash would refuse the command as well"), "{reason}");
    // A text that lexes but fails a wrapper check names that error, without the bash note.
    let reason = bash("env -u").unwrap();
    assert!(reason.contains("env -u takes a name"), "{reason}");
    assert!(!reason.contains("Bash would refuse"), "{reason}");
    // An ssh script that does not lex gets the quote-free form.
    let reason = bash("ssh host 'echo x").unwrap();
    assert!(reason.contains("ssh <host> bash -s < <file>"), "{reason}");
    assert!(reason.contains("scp"), "{reason}");
    // A command with no ssh call earns no such hint.
    assert!(!bash("env -u").unwrap().contains("bash -s < <file>"));
  }
}
