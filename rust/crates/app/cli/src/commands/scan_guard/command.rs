//! Reads the words of one simple command for the scan guards: the environment it sets, the command it runs after
//! its wrappers, the shell text it runs, and the ssh calls it makes. The ssh GPU guard, the tmpfs environment guard and
//! the worktree guard share these readings, and the walk that tracks each command's directory.

use std::collections::HashMap;
use std::ops::ControlFlow;

use charliebot_core::systemd::RUN_BINARY;

use crate::commands::shell_lexer::{self, Command};

/// The reserved words that can stand before a command word. They are skipped, not read as a command name.
pub(super) const KEYWORDS: &[&str] =
  &["!", "{", "}", "do", "done", "elif", "else", "fi", "if", "then", "until", "while"];

/// The shells whose `-c` argument, or stdin, is a command text.
pub const SHELLS: &[&str] = &["bash", "dash", "ksh", "sh", "zsh"];

/// The options of `uv run` that take a separate argument.
const UV_RUN_ARG_OPTIONS: &[&str] = &[
  "--with",
  "--python",
  "-p",
  "--directory",
  "--project",
  "--env-file",
  "--extra",
  "--group",
  "--package",
  "--index",
  "--index-url",
  "--extra-index-url",
  "--find-links",
  "-f",
  "--cache-dir",
  "--color",
  "--config-file",
  "--resolution",
  "--exclude-newer",
  "--only-group",
  "--no-group",
  "--refresh-package",
  "--upgrade-package",
  "--python-platform",
  "--link-mode",
  "--index-strategy",
  "--keyring-provider",
  "--reinstall-package",
  "--no-binary-package",
  "--no-build-package",
  "-C",
  "--config-setting",
];

/// The options of `sudo` that take a separate argument.
const SUDO_ARG_OPTIONS: &[&str] =
  &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-T", "-U", "--user", "--group"];

/// The long options of `systemd-run` that take a separate argument when written without `=`.
const SYSTEMD_RUN_LONG_ARG_OPTIONS: &[&str] = &[
  "--description",
  "--unit",
  "--slice",
  "--property",
  "--working-directory",
  "--uid",
  "--gid",
  "--nice",
  "--machine",
  "--host",
  "--service-type",
  "--timer-property",
  "--path-property",
  "--socket-property",
  "--on-active",
  "--on-boot",
  "--on-startup",
  "--on-unit-active",
  "--on-unit-inactive",
  "--on-calendar",
  "--on-clock-change",
  "--on-timezone",
  "--timer",
];

/// The short options of `systemd-run` that take an argument. `-E` sets an environment variable.
const SYSTEMD_RUN_SHORT_ARG_OPTIONS: &[char] = &['d', 'u', 's', 'p', 'E', 'M', 'H'];

/// The `xargs` options that take a separate argument.
const XARGS_ARG_OPTIONS: &[&str] = &["-a", "-d", "-E", "-I", "-L", "-n", "-P", "-s"];

/// One command after its wrappers: the environment it runs with, and its command word and arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
  pub env: Vec<(String, String)>,
  /// Directories selected by wrappers such as `env -C`, applied from outer to inner.
  pub chdir: Vec<String>,
  pub argv: Vec<String>,
  /// Each command after one wrapper, including the command before `uv run` removes its options.
  pub stages: Vec<Vec<String>>,
}

/// Reads one simple command's words. Leading assignments and each wrapper's assignments make up its environment, and
/// each wrapper is removed so that the command it runs is `argv[0]`.
pub fn unwrap(words: &[String]) -> Result<Invocation, String> {
  unwrap_with_env(words, Vec::new())
}

pub(super) fn unwrap_with_env(
  words: &[String],
  mut env: Vec<(String, String)>,
) -> Result<Invocation, String> {
  let mut chdir = Vec::new();
  let mut stages = Vec::new();
  let mut rest = words.to_vec();
  loop {
    let mut start = 0;
    while let Some(word) = rest.get(start) {
      if let Some(assignment) = assignment(word) {
        env.push(assignment);
      } else if !KEYWORDS.contains(&word.as_str()) {
        break;
      }
      start += 1;
    }
    rest.drain(..start);
    let Some(name) = rest.first().map(|word| base_name(word).to_string()) else {
      return Ok(Invocation { env, chdir, argv: Vec::new(), stages });
    };
    stages.push(rest.clone());
    match unwrap_wrapper(&name, &rest[1..], &mut env, &mut chdir)? {
      Some(next) => rest = next,
      None => return Ok(Invocation { env, chdir, argv: rest, stages }),
    }
  }
}

/// The `charliebot` subcommand that runs a command under the heavy-scan lock.
pub(super) const SCAN_RUN: &str = "scan-run";

/// The words left after a wrapper and its options, or `None` when `name` is not a wrapper.
fn unwrap_wrapper(
  name: &str,
  args: &[String],
  env: &mut Vec<(String, String)>,
  chdir: &mut Vec<String>,
) -> Result<Option<Vec<String>>, String> {
  let rest: Vec<String> = match name {
    "builtin" | "nohup" | "setsid" => from(skip_options(args, &[]), 0),
    "exec" => from(skip_options(args, &["-a"]), 0),
    "time" => from(skip_options(args, &["-f", "-o"]), 0),
    "nice" => from(skip_options(args, &["-n", "--adjustment"]), 0),
    "ionice" => from(skip_options(args, &["-c", "-n", "-p", "-P", "-u"]), 0),
    "stdbuf" => from(skip_options(args, &["-i", "-o", "-e"]), 0),
    "xargs" => from(skip_options(args, XARGS_ARG_OPTIONS), 0),
    "sudo" => from(skip_options(args, SUDO_ARG_OPTIONS), 0),
    "timeout" => from(skip_options(args, &["-k", "-s", "--kill-after", "--signal"]), 1),
    "command" => {
      if leading_flags(args).any(|flag| flag.contains('v') || flag.contains('V')) {
        return Ok(Some(Vec::new()));
      }
      from(skip_options(args, &[]), 0)
    }
    "taskset" => {
      // `-p` takes a mask and a process id, and runs no command.
      if leading_flags(args).any(|flag| flag.contains('p')) {
        return Ok(Some(Vec::new()));
      }
      from(skip_options(args, &[]), 1)
    }
    "uv" if args.first().is_some_and(|word| word == "run") => {
      from(skip_options(&args[1..], UV_RUN_ARG_OPTIONS), 0)
    }
    "env" => return env_wrapper(args, env, chdir).map(Some),
    // Every rule reads the command that `scan-run` runs.
    "charliebot" if args.first().is_some_and(|word| word == SCAN_RUN) => {
      from(skip_options(&args[1..], &[]), 0)
    }
    name if name == RUN_BINARY => return systemd_run(args, env).map(Some),
    _ => return Ok(None),
  };
  Ok(Some(rest))
}

/// `env [-i] [-u NAME] [-C DIR] [-S STRING] [NAME=VALUE]... [COMMAND ARG...]`. `-S` splits its string into words.
fn env_wrapper(
  args: &[String],
  env: &mut Vec<(String, String)>,
  chdir: &mut Vec<String>,
) -> Result<Vec<String>, String> {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    match arg.as_str() {
      "--" => {
        index += 1;
        break;
      }
      "-i" | "--ignore-environment" | "-" => {
        env.clear();
        index += 1;
      }
      "-0" | "-v" | "--null" | "--debug" => index += 1,
      "-u" | "--unset" => {
        let name = args.get(index + 1).ok_or("env -u takes a name")?;
        env.retain(|(key, _)| key != name);
        index += 2;
      }
      "-C" | "--chdir" => {
        chdir.push(args.get(index + 1).ok_or("env -C takes a directory")?.clone());
        index += 2;
      }
      "-S" | "--split-string" => {
        let text = args.get(index + 1).ok_or("env -S takes a string")?;
        return Ok(split_string(text, &args[index + 2..]));
      }
      _ if arg.starts_with("--split-string=") => {
        return Ok(split_string(&arg["--split-string=".len()..], &args[index + 1..]));
      }
      _ if arg.starts_with("-S") => return Ok(split_string(&arg[2..], &args[index + 1..])),
      _ if let Some(name) = arg.strip_prefix("--unset=").or_else(|| arg.strip_prefix("-u")) => {
        env.retain(|(key, _)| key != name);
        index += 1;
      }
      _ if let Some(directory) = arg.strip_prefix("--chdir=") => {
        chdir.push(directory.to_string());
        index += 1;
      }
      _ if let Some(directory) =
        arg.strip_prefix("-C").filter(|directory| !directory.is_empty()) =>
      {
        chdir.push(directory.to_string());
        index += 1;
      }
      _ if arg.starts_with('-') && arg != "-" => index += 1,
      _ => match assignment(arg) {
        Some(assignment) => {
          env.push(assignment);
          index += 1;
        }
        None => break,
      },
    }
  }
  Ok(from(args, index))
}

fn split_string(text: &str, tail: &[String]) -> Vec<String> {
  text.split_whitespace().map(String::from).chain(tail.iter().cloned()).collect()
}

/// `systemd-run [OPTION]... COMMAND ARG...`. `--setenv` and `-E` set the environment of the command.
fn systemd_run(args: &[String], env: &mut Vec<(String, String)>) -> Result<Vec<String>, String> {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" {
      index += 1;
      break;
    }
    if let Some(long) = arg.strip_prefix("--") {
      let (name, inline) = match long.split_once('=') {
        Some((name, value)) => (name, Some(value.to_string())),
        None => (long, None),
      };
      if name == "setenv" {
        let value = match inline {
          Some(value) => {
            index += 1;
            value
          }
          None => {
            index += 2;
            args.get(index - 1).ok_or("systemd-run --setenv takes a value")?.clone()
          }
        };
        env.extend(assignment(&value));
      } else if inline.is_none()
        && SYSTEMD_RUN_LONG_ARG_OPTIONS.contains(&format!("--{name}").as_str())
      {
        index += 2;
      } else {
        index += 1;
      }
    } else if arg.starts_with('-') && arg.len() > 1 {
      let flags: Vec<char> = arg[1..].chars().collect();
      let mut consumed_next = false;
      if let Some(at) = flags.iter().position(|flag| SYSTEMD_RUN_SHORT_ARG_OPTIONS.contains(flag)) {
        let attached: String = flags[at + 1..].iter().collect();
        let value = if attached.is_empty() {
          consumed_next = true;
          args.get(index + 1).ok_or("systemd-run takes a value for an option")?.clone()
        } else {
          attached
        };
        if flags[at] == 'E' {
          env.extend(assignment(&value));
        }
      }
      index += if consumed_next { 2 } else { 1 };
    } else {
      break;
    }
  }
  Ok(from(args, index))
}

/// The options of a command, skipped with the arguments that the listed options take. Each option word is one word, so
/// an attached argument such as `-n19` needs no entry.
fn skip_options<'a>(args: &'a [String], arg_options: &[&str]) -> &'a [String] {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if arg == "--" {
      index += 1;
      break;
    }
    if !arg.starts_with('-') || arg == "-" {
      break;
    }
    index += if arg_options.contains(&arg.as_str()) { 2 } else { 1 };
  }
  args.get(index..).unwrap_or(&[])
}

/// The `uv run` options before its command. Arguments after the command belong to that command.
pub fn uv_run_options(argv: &[String]) -> Option<&[String]> {
  if base_name(argv.first()?) != "uv" || argv.get(1).map(String::as_str) != Some("run") {
    return None;
  }
  let args = &argv[2..];
  let command = skip_options(args, UV_RUN_ARG_OPTIONS);
  Some(&args[..args.len() - command.len()])
}

fn leading_flags(args: &[String]) -> impl Iterator<Item = &String> {
  args.iter().take_while(|arg| arg.starts_with('-') && arg.as_str() != "-" && arg.as_str() != "--")
}

/// The words of `args` from `skip` on, copied.
fn from(args: &[String], skip: usize) -> Vec<String> {
  args.get(skip..).unwrap_or(&[]).to_vec()
}

/// A word that sets a variable: a name, then `=`, then the value. The value keeps any text after its `=`.
pub fn assignment(word: &str) -> Option<(String, String)> {
  let (name, value) = word.split_once('=')?;
  let mut chars = name.chars();
  let valid = chars.next().is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
    && chars.all(|character| character == '_' || character.is_ascii_alphanumeric());
  valid.then(|| (name.to_string(), value.to_string()))
}

/// The name of a command word without its directory.
pub fn base_name(word: &str) -> &str {
  word.rsplit_once('/').map_or(word, |(_, name)| name)
}

/// The shell text a command runs: the argument of a shell's `-c`, or the words of `eval`.
pub fn nested_text(argv: &[String]) -> Option<String> {
  let name = base_name(argv.first()?);
  if name == "eval" {
    return Some(argv[1..].join(" "));
  }
  if !SHELLS.contains(&name) {
    return None;
  }
  let flag = argv
    .iter()
    .skip(1)
    .position(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))?;
  argv.get(flag + 2).cloned()
}

/// Whether a command word runs a Python interpreter, such as `python` or `python3.11`.
pub(super) fn is_python(name: &str) -> bool {
  name
    .strip_prefix("python")
    .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// The module that `python -m` runs, with the arguments after it. A `-c` text or a script path runs no module.
pub(super) fn python_module(argv: &[String]) -> Option<(&str, &[String])> {
  if !is_python(base_name(argv.first()?)) {
    return None;
  }
  let mut index = 1;
  while let Some(arg) = argv.get(index) {
    if arg == "-m" {
      let module = argv.get(index + 1)?;
      return Some((module.as_str(), argv.get(index + 2..).unwrap_or(&[])));
    }
    if let Some(module) = arg.strip_prefix("-m").filter(|_| !arg.starts_with("--")) {
      return Some((module, argv.get(index + 1..).unwrap_or(&[])));
    }
    if arg == "-c" {
      return None;
    }
    index += if arg == "-W" || arg == "-X" { 2 } else { 1 };
    if !arg.starts_with('-') {
      return None;
    }
  }
  None
}

/// The assignments that `export`, `declare` and their kin set in a command: their `NAME=VALUE` arguments.
pub fn export_assignments(argv: &[String]) -> Vec<(String, String)> {
  match argv.first().map(String::as_str) {
    Some("export" | "declare" | "typeset" | "local" | "readonly") => {
      argv.iter().skip(1).filter_map(|arg| assignment(arg)).collect()
    }
    _ => Vec::new(),
  }
}

/// The short ssh options that take no argument, and those that take one. ssh reads them as getopt does.
pub(super) const SSH_FLAG_OPTIONS: &str = "1246AaCfGgKkMNnqsTtVvXxYy";
pub(super) const SSH_ARG_OPTIONS: &str = "BbcDEeFIiJLlmOoPpQRSWw";

/// The destination and the remote words of one ssh call. ssh reads its options among its words, as getopt does, so the
/// first word that is not an option is the destination and the words after it are the remote command. An option that
/// the guard does not know is an error, since its argument could hide the destination.
pub(crate) fn ssh_call(args: &[String]) -> Result<Option<(String, Vec<String>)>, String> {
  let mut positional = Vec::new();
  let mut index = 0;
  let mut options_done = false;
  while let Some(arg) = args.get(index) {
    index += 1;
    if options_done || !arg.starts_with('-') || arg == "-" {
      positional.push(arg.clone());
      continue;
    }
    if arg == "--" {
      options_done = true;
      continue;
    }
    let flags = &arg[1..];
    for (at, flag) in flags.char_indices() {
      if SSH_FLAG_OPTIONS.contains(flag) {
        continue;
      }
      if SSH_ARG_OPTIONS.contains(flag) {
        if at + flag.len_utf8() == flags.len() {
          index += 1;
        }
        break;
      }
      return Err(format!("ssh option -{flag} is not in the guard's option table"));
    }
  }
  let mut words = positional.into_iter();
  Ok(words.next().map(|destination| (destination, words.collect())))
}

/// The host of an ssh destination: `user@host`, with `[...]` around an IPv6 address removed.
pub(super) fn ssh_host(destination: &str) -> &str {
  let host = destination.rsplit_once('@').map_or(destination, |(_, host)| host);
  host.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')).unwrap_or(host)
}

/// Calls `visit` on each simple command of `text`, with the directory the command runs in, starting from `dir`. The
/// directory is per subshell scope: a `cd` that `visit` makes moves it for the commands after it in the same scope.
/// The first `Break` ends the walk and gives its value; `None` when no command breaks it.
pub(super) fn each_command_in_dir<T>(
  text: &str,
  dir: &str,
  visit: impl FnMut(&Command, &mut String) -> Result<ControlFlow<T>, String>,
) -> Result<Option<T>, String> {
  each_lexed_command_in_scope(shell_lexer::commands(text)?, dir.to_string(), visit)
}

/// Calls `visit` on each lexed command with the state of the subshell it runs in, which starts as its parent's. A
/// caller can attach input before walking the commands, as the tmp-delete guard does for a shell script sent through
/// ssh stdin.
pub(super) fn each_lexed_command_in_scope<S: Clone, T>(
  commands: Vec<Command>,
  state: S,
  mut visit: impl FnMut(&Command, &mut S) -> Result<ControlFlow<T>, String>,
) -> Result<Option<T>, String> {
  let mut states = HashMap::from([(Vec::<usize>::new(), state)]);
  for command in commands {
    for depth in 1..=command.scope.len() {
      let scope = command.scope[..depth].to_vec();
      if !states.contains_key(&scope) {
        let parent = command.scope[..depth - 1].to_vec();
        let inherited = states.get(&parent).expect("a command scope has a parent").clone();
        states.insert(scope, inherited);
      }
    }
    let state = states.get_mut(&command.scope).expect("the command scope has a state");
    if let ControlFlow::Break(value) = visit(&command, state)? {
      return Ok(Some(value));
    }
  }
  Ok(None)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(String::from).collect()
  }

  fn invocation(text: &str) -> Invocation {
    unwrap(&words(text)).expect("the words unwrap")
  }

  #[test]
  fn wrappers_pass_their_environment_to_the_command_they_run() {
    let found = invocation(
      "nohup taskset -c 0-3 nice -n 19 env CUDA_VISIBLE_DEVICES=0 PYTHONDONTWRITEBYTECODE=1 /venv/bin/python -I cal.py",
    );
    assert_eq!(found.argv, ["/venv/bin/python", "-I", "cal.py"]);
    assert_eq!(
      found.env,
      [
        ("CUDA_VISIBLE_DEVICES".to_string(), "0".to_string()),
        ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string())
      ]
    );
  }

  #[test]
  fn timeout_skips_its_duration_and_systemd_run_reads_its_setenv() {
    assert_eq!(
      invocation("timeout 60 ssh -o BatchMode=yes h x").argv,
      ["ssh", "-o", "BatchMode=yes", "h", "x"]
    );
    let found = invocation(
      "systemd-run --user --scope -q -p MemoryHigh=40G --setenv CUDA_VISIBLE_DEVICES=GPU-abc bash -c x",
    );
    assert_eq!(found.argv, ["bash", "-c", "x"]);
    assert_eq!(found.env, [("CUDA_VISIBLE_DEVICES".to_string(), "GPU-abc".to_string())]);
    assert_eq!(invocation("systemd-run --user --setenv=CUDA_VISIBLE_DEVICES=0 bash").env[0].1, "0");
  }

  #[test]
  fn env_s_splits_its_string_into_words() {
    let found = invocation("env -S CUDA_VISIBLE_DEVICES=0 python x.py");
    assert_eq!(found.argv, ["python", "x.py"]);
    assert_eq!(found.env[0].1, "0");
  }

  #[test]
  fn export_assignments_are_the_assignment_arguments_of_export() {
    let argv = words("export CUDA_VISIBLE_DEVICES=0,1");
    assert_eq!(
      export_assignments(&argv),
      [("CUDA_VISIBLE_DEVICES".to_string(), "0,1".to_string())]
    );
    assert!(export_assignments(&words("grep CUDA_VISIBLE_DEVICES=0 run.log")).is_empty());
  }

  #[test]
  fn scan_run_is_a_wrapper_so_every_rule_reads_the_command_it_runs() {
    let invocation = unwrap(&words("/usr/bin/charliebot scan-run -- git status")).unwrap();
    assert_eq!(invocation.argv, words("git status"));
    assert_eq!(
      unwrap(&words("charliebot usage scan")).unwrap().argv,
      words("charliebot usage scan")
    );
  }

  #[test]
  fn nested_text_reads_a_shell_c_argument_and_eval() {
    assert_eq!(nested_text(&words("bash -lc run now")).as_deref(), Some("run"));
    assert_eq!(nested_text(&words("/bin/sh -c x")).as_deref(), Some("x"));
    assert_eq!(nested_text(&words("eval a b")).as_deref(), Some("a b"));
    assert!(nested_text(&words("bash -s")).is_none());
  }
}
