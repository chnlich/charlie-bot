//! The tmpfs environment guard: refuses a Bash command that puts a virtualenv, or a uv, pip or Python cache, under
//! `/tmp`, `/dev/shm` or `/run/shm`.
//!
//! The roots are a fixed list, so every host gives the same verdict. A command that names no root and runs outside
//! them passes unread. Any other command is read as its shell reads it: wrappers are removed, `bash -c` texts, `--`
//! tails and `--cmd` texts are read as the commands they run, each ssh call's remote text is read from the remote home,
//! and `cd` moves the directory that relative paths resolve against. A word with an unexpanded `$` or a substitution
//! names no known path, so it is read as outside the roots. A command the guard cannot read is refused.

use std::ops::ControlFlow;

use charliebot_core::paths::{VENV_DIR_NAME, VIRTUAL_ENV_ENV, XDG_CACHE_HOME_ENV};
use charliebot_core::ssh::SSH_PROGRAM;

#[cfg(test)]
mod tests;

use super::command::{self as words, base_name, ssh_call};
use crate::commands::shell_lexer::{self, Command, SUBSTITUTION};

/// The tmpfs roots. A path at or under one of them lives in memory, so an environment or cache there is lost at reboot
/// and takes RAM.
const TMPFS_ROOTS: &[&str] = &["/tmp", "/dev/shm", "/run/shm"];

/// The variables whose value names an environment or cache directory. `TMPDIR` is not one: it is temporary space.
const CACHE_ENV_NAMES: &[&str] = &[
  "UV_CACHE_DIR",
  "UV_PROJECT_ENVIRONMENT",
  VIRTUAL_ENV_ENV,
  "PIP_CACHE_DIR",
  XDG_CACHE_HOME_ENV,
  "PYTHONPYCACHEPREFIX",
];

/// The `uv` options whose value is a cache or install directory.
const UV_DIR_OPTIONS: &[&str] = &["--cache-dir", "--target"];

/// The `pip` options whose value is a cache or install directory.
const PIP_DIR_OPTIONS: &[&str] = &["--cache-dir", "--target", "-t", "--prefix", "--root"];

/// The options of a virtualenv creator that take a separate argument, so the word after one is not a path.
pub(super) const VENV_ARG_OPTIONS: &[&str] = &[
  "-p",
  "--python",
  "--prompt",
  "--python-preference",
  "--link-mode",
  "--index-url",
  "--extra-index-url",
  "--index-strategy",
  "--keyring-provider",
  "--config-file",
  "--cache-dir",
  "--color",
  "--directory",
  "--project",
];

/// The options of `ln` and `mkdir` that take a separate argument.
const LN_ARG_OPTIONS: &[&str] = &["-t", "--target-directory", "-S", "--suffix"];
const MKDIR_ARG_OPTIONS: &[&str] = &["-m", "--mode"];

/// The name endings that mark a directory as a virtualenv or a cache. `pycache` ends in `cache`.
const CACHE_DIR_SUFFIXES: &[&str] = &["venv", "cache"];

/// The home directory, which no tmpfs root is under. A remote shell starts there, and a directory the guard cannot
/// resolve is read as there.
const HOME_DIR: &str = "~";

/// The refusal for a Bash command that puts a virtualenv or a package or Python cache under a tmpfs root, or `None`
/// when the command runs. `cwd` is the hook's working directory. A command the guard cannot read is refused, so an
/// unreadable command never passes.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  if !under_tmpfs(&normalize(cwd)) && !TMPFS_ROOTS.iter().any(|root| command.contains(root)) {
    return None;
  }
  match check_text(command, cwd) {
    Ok(path) => path.map(|path| refusal_text(&path)),
    Err(error) => {
      Some(format!("tmp_env guard could not check this command, so it refuses it: {error}"))
    }
  }
}

fn refusal_text(path: &str) -> String {
  format!(
    "This command puts a virtualenv or a uv, pip or Python cache under {path}, a tmpfs path. Put the virtual \
     environment in ~/scripts/<YYYYMMDD>_<slug>/ or ~/tools/, and leave package and tool caches at each tool's default \
     location: do not set UV_CACHE_DIR or --cache-dir to a /tmp path. /tmp stays for small disposable scratch files and \
     pytest temporary directories."
  )
}

/// The tmpfs path that the first refused command of `text` puts an environment or cache under, reading `text` in `dir`.
fn check_text(text: &str, dir: &str) -> Result<Option<String>, String> {
  words::each_command_in_dir(text, dir, |command, dir| {
    Ok(check_command(command, dir)?.map_or(ControlFlow::Continue(()), ControlFlow::Break))
  })
}

/// The tmpfs path that one simple command refuses, or `None`. `dir` is the directory the command runs in, and a `cd`
/// command moves it.
fn check_command(command: &Command, dir: &mut String) -> Result<Option<String>, String> {
  let invocation = words::unwrap(&command.words)?;
  let argv = invocation.argv.as_slice();
  let here = dir.clone();
  let command_dir =
    invocation.chdir.iter().fold(here.clone(), |dir, target| cd_target(Some(target), &dir));
  let assignments = invocation.env.iter().cloned().chain(words::export_assignments(argv));
  for (name, value) in assignments {
    if CACHE_ENV_NAMES.contains(&name.as_str())
      && let Some(path) = tmpfs_path(&value, &command_dir)
    {
      return Ok(Some(path));
    }
  }
  let Some(first) = argv.first() else {
    return Ok(None);
  };
  let name = base_name(first);
  if name == "cd" {
    *dir = cd_target(argv.get(1).map(String::as_str), &here);
    return Ok(None);
  }
  if name == SSH_PROGRAM {
    return check_ssh(&argv[1..], command.stdin.as_deref());
  }
  if let Some(path) = creates_venv(argv, &command_dir)
    .or_else(|| package_dir_flag(&invocation.stages, &command_dir))
    .or_else(|| links_venv(argv, &command_dir))
    .or_else(|| makes_cache_dir(argv, &command_dir))
    .or_else(|| runs_tmp_venv(argv, &command_dir))
    .or_else(|| inline_venv(argv, &command_dir))
  {
    return Ok(Some(path));
  }
  if let Some(index) = argv.iter().position(|arg| arg == "--")
    && index + 1 < argv.len()
  {
    let tail = Command {
      words: argv[index + 1..].to_vec(),
      expansions: vec![false; argv.len() - index - 1],
      expansion_sites: vec![Vec::new(); argv.len() - index - 1],
      substitutions: Vec::new(),
      literal_dollars: Vec::new(),
      disguised_keyword: false,
      redirects: Vec::new(),
      stdin: command.stdin.clone(),
      heredoc_expansions: command.heredoc_expansions,
      heredoc_body: command.heredoc_body.clone(),
      scope: command.scope.clone(),
      piped: command.piped,
      background: command.background,
      line: command.line,
    };
    let mut tail_dir = command_dir.clone();
    if let Some(path) = check_command(&tail, &mut tail_dir)? {
      return Ok(Some(path));
    }
  }
  let mut texts: Vec<String> = option_texts(argv).into_iter().map(str::to_string).collect();
  texts.extend(words::nested_text(argv));
  for text in texts {
    if let Some(path) = check_text(&text, &command_dir)? {
      return Ok(Some(path));
    }
  }
  match command.stdin.as_deref() {
    Some(script) if words::SHELLS.contains(&name) => check_text(script, &command_dir),
    _ => Ok(None),
  }
}

/// The remote text of one ssh call, read from the remote home. A script on stdin is read the same way when the remote
/// command runs a shell.
fn check_ssh(args: &[String], stdin: Option<&str>) -> Result<Option<String>, String> {
  let Some((_, remote)) = ssh_call(args)? else {
    return Ok(None);
  };
  let remote_text = remote.join(" ");
  if let Some(path) = check_text(&remote_text, HOME_DIR)? {
    return Ok(Some(path));
  }
  match stdin {
    Some(script) if runs_shell(&remote_text)? => check_text(script, HOME_DIR),
    _ => Ok(None),
  }
}

/// Whether one of the simple commands of `text` runs a shell, after its wrappers.
fn runs_shell(text: &str) -> Result<bool, String> {
  for command in shell_lexer::commands(text)? {
    let invocation = words::unwrap(&command.words)?;
    if invocation.argv.first().is_some_and(|name| words::SHELLS.contains(&base_name(name))) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The directory after `cd` to `target`: home when no target is given, the same directory for `-` (its previous one is
/// not tracked), and otherwise the target resolved against `dir`.
pub(super) fn cd_target(target: Option<&str>, dir: &str) -> String {
  match target {
    None => HOME_DIR.to_string(),
    Some("-") => dir.to_string(),
    Some(target) => resolve(target, dir).unwrap_or_else(|| HOME_DIR.to_string()),
  }
}

/// The shell texts that `--cmd` and `--command` options carry, in their separate and `=` forms.
pub(super) fn option_texts(argv: &[String]) -> Vec<&str> {
  let mut texts = Vec::new();
  let indexed = argv.iter().enumerate();
  for (index, arg) in indexed {
    if arg == "--cmd" || arg == "--command" {
      texts.extend(argv.get(index + 1).map(String::as_str));
    } else if let Some(text) = arg.strip_prefix("--cmd=").or_else(|| arg.strip_prefix("--command="))
    {
      texts.push(text);
    }
  }
  texts
}

/// The tool a command runs and its arguments. A Python module names the tool: `python -m pip` runs `pip`.
pub(super) fn tool_call(argv: &[String]) -> Option<(&str, &[String])> {
  if let Some((module, args)) = words::python_module(argv) {
    return Some((module, args));
  }
  let (first, args) = argv.split_first()?;
  Some((base_name(first), args))
}

/// A virtualenv creator whose target lies under a tmpfs root: `uv venv`, `virtualenv`, `pyvenv`, or `python -m venv` or
/// `-m virtualenv`. `uv venv` without a path operand defaults to `.venv` in `dir`.
fn creates_venv(argv: &[String], dir: &str) -> Option<String> {
  let (tool, args) = tool_call(argv)?;
  let found = match tool {
    "uv" if args.first().is_some_and(|word| word == "venv") => {
      operands(&args[1..], VENV_ARG_OPTIONS)
    }
    "pyvenv" | "virtualenv" | "venv" => operands(args, VENV_ARG_OPTIONS),
    _ => return None,
  };
  if found.is_empty() {
    return if tool == "uv" { tmpfs_path(VENV_DIR_NAME, dir) } else { None };
  }
  found.iter().find_map(|operand| tmpfs_path(operand, dir))
}

/// A `uv` or `pip` option that points a cache or install target under a tmpfs root. The words are the command's own
/// words, so the options of `uv run` count too.
fn package_dir_flag(stages: &[Vec<String>], dir: &str) -> Option<String> {
  stages.iter().find_map(|stage| {
    let (tool, args) = tool_call(stage)?;
    let options = match tool {
      "uv" => UV_DIR_OPTIONS,
      "pip" | "pip3" => PIP_DIR_OPTIONS,
      _ => return None,
    };
    let args = words::uv_run_options(stage).unwrap_or(args);
    (0..args.len()).find_map(|at| {
      options
        .iter()
        .find_map(|option| option_value(args, at, option))
        .and_then(|value| tmpfs_path(value, dir))
    })
  })
}

/// The value that `args[at]` gives to `option`: the next word, the text after `=`, or a short option's attached text.
fn option_value<'a>(args: &'a [String], at: usize, option: &str) -> Option<&'a str> {
  let arg = args[at].as_str();
  if arg == option {
    return args.get(at + 1).map(String::as_str);
  }
  if let Some(value) = arg.strip_prefix(option).and_then(|rest| rest.strip_prefix('=')) {
    return Some(value);
  }
  if option.starts_with("--") {
    return None;
  }
  arg.strip_prefix(option).filter(|rest| !rest.is_empty())
}

/// `ln` that makes a link under a tmpfs root to a path named like a venv, or from a tmpfs path to one: one operand lies
/// under a root and another operand's name ends in `venv`.
fn links_venv(argv: &[String], dir: &str) -> Option<String> {
  let (first, args) = argv.split_first()?;
  if base_name(first) != "ln" {
    return None;
  }
  let found = operands(args, LN_ARG_OPTIONS);
  let tmp_at = found.iter().position(|operand| tmpfs_path(operand, dir).is_some())?;
  let names_venv = found
    .iter()
    .enumerate()
    .any(|(at, operand)| at != tmp_at && base_name(operand).ends_with("venv"));
  if names_venv { tmpfs_path(found[tmp_at], dir) } else { None }
}

/// `mkdir` of a directory under a tmpfs root whose name ends in `venv` or `cache`, unless the name also names pytest.
fn makes_cache_dir(argv: &[String], dir: &str) -> Option<String> {
  let (first, args) = argv.split_first()?;
  if base_name(first) != "mkdir" {
    return None;
  }
  operands(args, MKDIR_ARG_OPTIONS).into_iter().find_map(|operand| {
    let path = tmpfs_path(operand, dir)?;
    let name = base_name(&path);
    let refused =
      !name.contains("pytest") && CACHE_DIR_SUFFIXES.iter().any(|suffix| name.ends_with(suffix));
    refused.then_some(path)
  })
}

/// A program of a virtualenv under a tmpfs root, run from its path: `<venv>/bin/<interpreter or tool>` as the command
/// word, or the file of `source` or `.` that activates it.
fn runs_tmp_venv(argv: &[String], dir: &str) -> Option<String> {
  let (first, args) = argv.split_first()?;
  let (word, names) = if matches!(base_name(first), "source" | ".") {
    (args.first()?, is_activate as fn(&str) -> bool)
  } else {
    (first, is_interpreter as fn(&str) -> bool)
  };
  let path = tmpfs_path(word, dir)?;
  venv_program(&path, names).then_some(path)
}

/// Whether `path` is a file of a virtualenv: a `bin` directory under a name that contains `venv`, and a file whose name
/// passes `names`.
fn venv_program(path: &str, names: fn(&str) -> bool) -> bool {
  let parts: Vec<&str> = path.split('/').collect();
  parts
    .windows(3)
    .any(|window| window[0].contains("venv") && window[1] == "bin" && names(window[2]))
}

fn is_interpreter(name: &str) -> bool {
  name.starts_with("python")
    || name.starts_with("pip")
    || matches!(name, "uv" | "pytest" | "virtualenv")
}

fn is_activate(name: &str) -> bool {
  name.starts_with("activate")
}

/// `python -c` code that passes a direct tmpfs path to `venv.create` or `virtualenv.cli_run`.
fn inline_venv(argv: &[String], dir: &str) -> Option<String> {
  let (first, args) = argv.split_first()?;
  if !words::is_python(base_name(first)) {
    return None;
  }
  let code = args.windows(2).find(|pair| pair[0] == "-c").map(|pair| pair[1].as_str())?;
  inline_call_path(code, "venv.create(", false, dir)
    .or_else(|| inline_call_path(code, "virtualenv.cli_run(", true, dir))
}

/// The direct path argument of one inline venv-creation call. For `virtualenv.cli_run`, the first command-line word is
/// the target; for `venv.create`, the path is its first positional argument or `env_dir` keyword.
fn inline_call_path(code: &str, call: &str, cli_args: bool, dir: &str) -> Option<String> {
  call_arguments(code, call).into_iter().find_map(|arguments| {
    let argument = if cli_args {
      let list = arguments.trim().strip_prefix('[')?.strip_suffix(']')?;
      first_argument(list, ']')?
    } else {
      let first = first_argument(arguments, ')')?;
      first
        .split_once('=')
        .filter(|(name, _)| name.trim() == "env_dir")
        .map_or(first, |(_, value)| value)
    };
    let path = string_literal(argument)?;
    tmpfs_path(path, dir)
  })
}

/// The argument text for each call to `call` outside a Python string or comment.
fn call_arguments<'a>(code: &'a str, call: &str) -> Vec<&'a str> {
  let mut quote = None;
  let mut triple = false;
  let mut escaped = false;
  let mut comment = false;
  let chars: Vec<char> = code.chars().collect();
  let offsets: Vec<usize> = code.char_indices().map(|(offset, _)| offset).collect();
  let mut found = Vec::new();
  let mut index = 0;
  while index < chars.len() {
    let character = chars[index];
    if comment {
      if character == '\n' {
        comment = false;
      }
      index += 1;
      continue;
    }
    if let Some(delimiter) = quote {
      if escaped {
        escaped = false;
      } else if character == '\\' {
        escaped = true;
      } else if character == delimiter
        && (!triple
          || chars.get(index + 1) == Some(&delimiter) && chars.get(index + 2) == Some(&delimiter))
      {
        if triple {
          index += 2;
        }
        quote = None;
        triple = false;
      }
      index += 1;
      continue;
    }
    if character == '#' {
      comment = true;
      index += 1;
      continue;
    }
    if matches!(character, '\'' | '"') {
      quote = Some(character);
      triple = chars.get(index + 1) == Some(&character) && chars.get(index + 2) == Some(&character);
      if triple {
        index += 2;
      }
      index += 1;
      continue;
    }
    let offset = offsets[index];
    let identifier_before = code[..offset]
      .chars()
      .next_back()
      .is_some_and(|previous| previous == '_' || previous.is_ascii_alphanumeric());
    if !identifier_before && code[offset..].starts_with(call) {
      let start = offset + call.len();
      if let Some(arguments) = first_argument(&code[start..], ')') {
        found.push(arguments);
      }
    }
    index += 1;
  }
  found
}

/// The first Python argument up to a comma or the closing delimiter, respecting nested values and quoted strings.
fn first_argument(text: &str, close: char) -> Option<&str> {
  let mut quote = None;
  let mut escaped = false;
  let mut depth = 0usize;
  let start = text.len() - text.trim_start().len();
  for (offset, character) in text[start..].char_indices() {
    if let Some(delimiter) = quote {
      if escaped {
        escaped = false;
      } else if character == '\\' {
        escaped = true;
      } else if character == delimiter {
        quote = None;
      }
      continue;
    }
    match character {
      '\'' | '"' => quote = Some(character),
      '(' | '[' | '{' => depth += 1,
      ')' | ']' | '}' if depth > 0 => depth -= 1,
      ',' if depth == 0 => return Some(&text[start..start + offset]),
      character if character == close && depth == 0 => return Some(&text[start..start + offset]),
      _ => {}
    }
  }
  (depth == 0).then_some(&text[start..])
}

/// The contents of a directly quoted Python string literal, without evaluating escapes or expressions.
fn string_literal(text: &str) -> Option<&str> {
  let text = text.trim();
  let delimiter = text.chars().next()?;
  if !matches!(delimiter, '\'' | '"') {
    return None;
  }
  let mut escaped = false;
  for (offset, character) in text[delimiter.len_utf8()..].char_indices() {
    if escaped {
      escaped = false;
    } else if character == '\\' {
      escaped = true;
    } else if character == delimiter {
      return Some(&text[delimiter.len_utf8()..delimiter.len_utf8() + offset]);
    }
  }
  None
}

/// The operands of a command's arguments: the words that are not options. The word after each option in `arg_options`
/// is not an operand, and the words after `--` are.
pub(super) fn operands<'a>(args: &'a [String], arg_options: &[&str]) -> Vec<&'a str> {
  let mut found = Vec::new();
  let mut options_done = false;
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    index += 1;
    if options_done || !arg.starts_with('-') || arg == "-" {
      found.push(arg.as_str());
    } else if arg == "--" {
      options_done = true;
    } else if arg_options.contains(&arg.as_str()) {
      index += 1;
    }
  }
  found
}

/// The tmpfs path that `word` names in `dir`, when it lies under a tmpfs root.
fn tmpfs_path(word: &str, dir: &str) -> Option<String> {
  resolve(word, dir).filter(|path| under_tmpfs(path))
}

/// The normal path that `word` names in `dir`: an absolute or home word as written, and a relative word joined onto
/// `dir`. A word with an expansion names no known path, so it gives `None`.
pub(super) fn resolve(word: &str, dir: &str) -> Option<String> {
  if word.is_empty() || word.contains(['$', SUBSTITUTION]) {
    return None;
  }
  let joined = if word.starts_with('/') || word.starts_with('~') {
    word.to_string()
  } else {
    format!("{dir}/{word}")
  };
  Some(normalize(&joined))
}

/// The path with its `.` and `..` parts removed, without touching the file system.
pub(super) fn normalize(path: &str) -> String {
  let absolute = path.starts_with('/');
  let mut parts: Vec<&str> = Vec::new();
  for part in path.split('/') {
    match part {
      "" | "." => {}
      ".." if parts.last().is_some_and(|last| *last != "..") => {
        parts.pop();
      }
      ".." if absolute => {}
      _ => parts.push(part),
    }
  }
  let joined = parts.join("/");
  if absolute { format!("/{joined}") } else { joined }
}

fn under_tmpfs(path: &str) -> bool {
  TMPFS_ROOTS
    .iter()
    .any(|root| path == *root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/')))
}
