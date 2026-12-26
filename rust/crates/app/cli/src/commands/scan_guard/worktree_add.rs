//! The worktree guard: refuses a Bash command whose `git worktree add` creates a worktree outside `paths.worktree_dir`.
//!
//! The root is `paths.worktree_dir` of the profile home's `config.yaml`, read on its own. A target is the path that git
//! resolves: a relative target joins the directory the command runs in, which `git -C`, `env -C`, `cd` and the text of
//! a `sh -c` move, and `~` and `$HOME` expand. A target passes when it lies strictly under the root. A target the guard
//! cannot read is refused, such as a substitution, another expansion, a relative target under a directory the guard
//! cannot follow, or a `git worktree add` whose path `xargs` takes from its input, either because it has no path or
//! because a replacement string such as `-I{}` stands for it. Every other git subcommand passes. A script file that a
//! command runs is not read, and the remote text of an ssh call is not read either, since a remote host has its own
//! worktree root.
//!
//! A target that starts with a variable reads as the value its text sets once (`words::once_set_value`).

use std::ops::ControlFlow;
use std::path::Path;
use std::slice::Iter;

use charliebot_core::config::{ConfigSection, PathsConfig};
use charliebot_core::config_section::load_section;
use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::home::charliebot_home_dir;
use charliebot_core::paths;

use super::command::{self as words, base_name};
use super::words::{once_set_value, referenced_name};
use crate::commands::hook_io;
use crate::commands::shell_lexer::{Command, SUBSTITUTION};

#[cfg(test)]
mod tests;

/// The directory of a command this guard cannot follow. It is not absolute, so a relative path under it does not
/// resolve.
const UNKNOWN_DIR: &str = "?";

/// The global options of `git` that take no value.
const GIT_FLAG_OPTIONS: &[&str] = &[
  "--bare",
  "--no-replace-objects",
  "-p",
  "-P",
  "--paginate",
  "--no-pager",
  "--literal-pathspecs",
  "--glob-pathspecs",
  "--noglob-pathspecs",
  "--icase-pathspecs",
  "--no-optional-locks",
];

/// The global options of `git` that take the next word as their value. `-C` is read apart from these, since it moves
/// the directory.
const GIT_VALUE_OPTIONS: &[&str] =
  &["-c", "--config-env", "--git-dir", "--namespace", "--work-tree"];

/// The `git worktree add` options that take no value, as short letters that may be bundled (`-fq`) and as long names.
const ADD_FLAG_LETTERS: &str = "fdq";
const ADD_FLAG_NAMES: &[&str] = &[
  "--force",
  "--no-force",
  "--detach",
  "--no-detach",
  "--orphan",
  "--no-orphan",
  "--checkout",
  "--no-checkout",
  "--lock",
  "--no-lock",
  "--quiet",
  "--no-quiet",
  "--track",
  "--no-track",
  "--guess-remote",
  "--no-guess-remote",
  "--relative-paths",
  "--no-relative-paths",
];

/// Where one `git worktree add` puts its worktree.
enum Target {
  /// The absolute path, with `.` and `..` folded.
  Path(String),
  /// A place this guard cannot read.
  Unreadable,
}

impl Target {
  fn inside(&self, root: &str) -> bool {
    match self {
      Target::Path(path) => is_under(path, root),
      Target::Unreadable => false,
    }
  }
}

/// The refusal for a Bash command that runs `git worktree add` on a target outside the worktree root, or `None`.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  match check(command, cwd, configured_root) {
    Ok(reason) => reason,
    Err(error) => {
      Some(format!("worktree_add guard could not check this command, so it refuses it: {error}"))
    }
  }
}

/// The verdict for `command` run in `cwd`. The root is read only when the command runs `git worktree add`.
fn check(
  command: &str,
  cwd: &str,
  root: impl FnOnce() -> Result<String, String>,
) -> Result<Option<String>, String> {
  let mut targets = Vec::new();
  collect_targets(command, cwd, &mut targets)?;
  if targets.is_empty() {
    return Ok(None);
  }
  let root = root()?;
  Ok(targets.iter().find(|target| !target.inside(&root)).map(|target| refusal_text(target, &root)))
}

/// The worktree root: `paths.worktree_dir` from the profile home's `config.yaml`, read on its own, with `~` expanded.
pub(super) fn configured_root() -> Result<String, String> {
  let home = charliebot_home_dir().map_err(|error| error.to_string())?;
  let value = load_section(&home, &ConfigSection::of::<PathsConfig>(&[]))
    .map_err(|error| error.to_string())?;
  let config = value.downcast_ref::<PathsConfig>().expect("the paths section parses as its model");
  Ok(paths::expanduser(&config.worktree_dir))
}

fn refusal_text(target: &Target, root: &str) -> String {
  match target {
    Target::Path(path) => format!(
      "This command runs `git worktree add` at {path}, which lies outside paths.worktree_dir ({root}). Create the \
       worktree under {root}, for example at {root}/<name>."
    ),
    Target::Unreadable => format!(
      "This command runs `git worktree add` at a path this guard cannot read. Give the worktree a literal path under \
       paths.worktree_dir ({root}), for example {root}/<name>."
    ),
  }
}

/// Whether `path` lies strictly under `root`: a path equal to `root` does not.
fn is_under(path: &str, root: &str) -> bool {
  Path::new(path).strip_prefix(root).is_ok_and(|rest| rest.components().next().is_some())
}

/// Adds the target of each `git worktree add` in `text`, run in `dir`, including those in its shell texts.
fn collect_targets(text: &str, dir: &str, targets: &mut Vec<Target>) -> Result<(), String> {
  words::each_command_in_dir::<()>(text, dir, |command, dir| {
    collect_command(command, text, dir, targets)?;
    Ok(ControlFlow::Continue(()))
  })?;
  Ok(())
}

/// Adds the targets of one simple command, and then moves `dir` when the command is a `cd`. A command that moves the
/// directory in a way this guard does not read leaves it unknown.
fn collect_command(
  command: &Command,
  text: &str,
  dir: &mut String,
  targets: &mut Vec<Target>,
) -> Result<(), String> {
  let here = dir.clone();
  let invocation = words::unwrap(&command.words)?;
  let argv = invocation.argv.as_slice();
  let command_dir =
    invocation.chdir.iter().fold(here.clone(), |dir, target| cd_target(Some(target), &dir));
  let replaced = xargs_replaces(&invocation.stages);
  if let Some(target) = git_worktree_add(argv, text, &command_dir)? {
    targets.push(if replaced { Target::Unreadable } else { target });
  }
  if let Some(text) = words::nested_text(argv) {
    let mut nested = Vec::new();
    collect_targets(&text, &command_dir, &mut nested)?;
    targets
      .extend(nested.into_iter().map(|target| if replaced { Target::Unreadable } else { target }));
  }
  let Some(first) = argv.first() else {
    return Ok(());
  };
  let name = base_name(first);
  if let Some(script) = command.stdin.as_deref()
    && words::SHELLS.contains(&name)
  {
    collect_targets(script, &command_dir, targets)?;
  }
  let moved = match name {
    "cd" => Some(cd_target(cd_operand(&argv[1..]), &here)),
    "pushd" | "popd" | "eval" | "source" | "." => Some(UNKNOWN_DIR.to_string()),
    _ => None,
  };
  if let Some(moved) = moved {
    *dir = moved;
  }
  Ok(())
}

/// The directory operand of `cd`: its first word that is not an option. `-` is an operand, and it leaves the directory
/// unknown, since the guard does not track the previous directory.
fn cd_operand(args: &[String]) -> Option<&str> {
  args.iter().map(String::as_str).find(|arg| !matches!(*arg, "-L" | "-P" | "-e" | "-@" | "--"))
}

/// The directory after `cd` to `target`: home when no target is given, and otherwise the target resolved against `dir`.
/// `cd -` and a target that does not resolve leave the directory unknown.
fn cd_target(target: Option<&str>, dir: &str) -> String {
  let resolved = match target {
    None => expand_home("~"),
    Some("-") => None,
    Some(target) => resolve(target, dir),
  };
  resolved.unwrap_or_else(|| UNKNOWN_DIR.to_string())
}

/// The `xargs` options that put each input word into the command's words in place of a replacement string.
const XARGS_REPLACE_OPTIONS: &[&str] = &["-I", "-i", "-J", "--replace"];

/// Whether an `xargs` among `stages` fills a replacement string of its command with the input words. Such a path is
/// the input's, not the text written here, so the guard cannot read it.
fn xargs_replaces(stages: &[Vec<String>]) -> bool {
  stages.iter().any(|stage| {
    stage.first().is_some_and(|first| base_name(first) == "xargs")
      && stage
        .iter()
        .any(|word| XARGS_REPLACE_OPTIONS.iter().any(|option| word.starts_with(option)))
  })
}

/// The target of the `git worktree add` that `argv`, a command of `text`, runs in `dir`, or `None` when `argv` runs no
/// such command.
fn git_worktree_add(argv: &[String], text: &str, dir: &str) -> Result<Option<Target>, String> {
  let Some(first) = argv.first() else {
    return Ok(None);
  };
  if base_name(first) != GIT_PROGRAM {
    return Ok(None);
  }
  let mut dir = dir.to_string();
  let mut index = 1;
  while let Some(word) = argv.get(index) {
    index += if word == "-C" {
      let Some(target) = argv.get(index + 1) else {
        return Ok(None);
      };
      dir = cd_target(Some(target), &dir);
      2
    } else if GIT_VALUE_OPTIONS.contains(&word.as_str()) {
      2
    } else if GIT_FLAG_OPTIONS.contains(&word.as_str())
      || (word.starts_with("--") && word.contains('='))
    {
      1
    } else {
      break;
    };
  }
  let Some(subcommand) = argv.get(index) else {
    return Ok(None);
  };
  if subcommand != "worktree" || argv.get(index + 1).map(String::as_str) != Some("add") {
    let adds_worktree =
      argv[index..].windows(2).any(|pair| pair[0] == "worktree" && pair[1] == "add");
    if subcommand.starts_with('-') && adds_worktree {
      return Err(format!("the guard does not read the git option {subcommand}"));
    }
    return Ok(None);
  }
  let mut args = argv[index + 2..].iter();
  // No positional `<path>` means git takes it from elsewhere, such as the stdin that `xargs` appends to the words, so
  // the target is unreadable.
  let path = loop {
    let Some(arg) = args.next() else {
      break None;
    };
    if arg == "--" {
      break args.next();
    }
    if arg == "-" || !arg.starts_with('-') {
      break Some(arg);
    }
    skip_add_option(arg, &mut args)?;
  };
  Ok(Some(path.map_or(Target::Unreadable, |path| target(&with_value(path, text), &dir))))
}

/// Reads one `git worktree add` option word `arg`, and takes its value from `args` when the option has one.
fn skip_add_option(arg: &str, args: &mut Iter<'_, String>) -> Result<(), String> {
  if let Some(long) = arg.strip_prefix("--") {
    if long == "reason" {
      args.next();
    } else if !long.starts_with("reason=") && !ADD_FLAG_NAMES.contains(&arg) {
      return Err(unknown_add_option(arg));
    }
    return Ok(());
  }
  let cluster = &arg[1..];
  for (position, letter) in cluster.char_indices() {
    if ADD_FLAG_LETTERS.contains(letter) {
      continue;
    }
    if letter == 'b' || letter == 'B' {
      if position + 1 == cluster.len() {
        args.next();
      }
      return Ok(());
    }
    return Err(unknown_add_option(arg));
  }
  Ok(())
}

fn unknown_add_option(arg: &str) -> String {
  format!("the guard does not read the git worktree add option {arg}")
}

/// `path` with a leading `$NAME` or `${NAME}` replaced by the value that `text` sets once. Any other path, and one whose
/// variable has no such value, stays as written.
fn with_value(path: &str, text: &str) -> String {
  let (first, rest) = path.split_at(path.find('/').unwrap_or(path.len()));
  let value = referenced_name(first).and_then(|name| once_set_value(text, name));
  value.map_or_else(|| path.to_string(), |value| format!("{value}{rest}"))
}

/// The target that `path` names in `dir`.
fn target(path: &str, dir: &str) -> Target {
  resolve(path, dir).map_or(Target::Unreadable, Target::Path)
}

/// The absolute path that `word` names in `dir`, with `.` and `..` folded. `None` when the word has an expansion this
/// guard does not read, or when no absolute path results.
fn resolve(word: &str, dir: &str) -> Option<String> {
  let expanded = expand_home(word)?;
  if expanded.is_empty() || expanded.contains(['$', SUBSTITUTION]) {
    return None;
  }
  let joined = if expanded.starts_with('/') { expanded } else { format!("{dir}/{expanded}") };
  hook_io::absolute_file_path(&joined, None)
}

/// `word` with a leading `~`, `~user`, `$HOME` or `${HOME}` replaced by its home directory. `None` when that home is
/// not known, since the word then names no absolute path.
fn expand_home(word: &str) -> Option<String> {
  let home = || paths::expanduser("~");
  let expanded = match word.strip_prefix("$HOME").or_else(|| word.strip_prefix("${HOME}")) {
    Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", home()),
    _ => paths::expanduser(word),
  };
  (!expanded.starts_with('~')).then_some(expanded)
}
