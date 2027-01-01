//! The checkout places that the checkout rules read: `paths.workspace_dirs`, which holds the shared checkouts, and
//! `paths.worktree_dir`, where a task's own worktree lies. The rules also share the walk over a Bash command's simple
//! commands, which gives each one its environment and the directory it runs in.

use std::ffi::OsString;
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

use charliebot_core::config::{ConfigSection, PathsConfig};
use charliebot_core::config_section::load_section;
use charliebot_core::home::charliebot_home_dir;
use charliebot_core::paths;
use charliebot_core::running_release::BINARY_NAME;

use super::command::{self as words, base_name};
use super::tmp_env;
use crate::commands::shell_lexer::SUBSTITUTION;

/// The places the checkout rules compare against, read from the profile's `paths` section, with `~` expanded.
pub(super) struct Roots {
  pub workspaces: Vec<String>,
  pub worktree: String,
}

impl Roots {
  /// Whether `path` lies in a shared checkout: strictly under a workspace dir, and outside the task worktree dir.
  pub(super) fn is_shared(&self, path: &Path) -> bool {
    self.workspaces.iter().any(|workspace| strictly_under(path, workspace))
      && !within(path, &self.worktree)
  }
}

/// The `paths` roots of the profile home's `config.yaml`, read on their own.
pub(super) fn roots() -> Result<Roots, String> {
  let home = charliebot_home_dir().map_err(|error| error.to_string())?;
  let value = load_section(&home, &ConfigSection::of::<PathsConfig>(&[]))
    .map_err(|error| error.to_string())?;
  let config = value.downcast_ref::<PathsConfig>().expect("the paths section parses as its model");
  Ok(Roots {
    workspaces: config
      .workspace_dirs
      .iter()
      .map(|dir| tmp_env::normalize(&paths::expanduser(dir)))
      .collect(),
    worktree: tmp_env::normalize(&paths::expanduser(&config.worktree_dir)),
  })
}

/// Whether `path` lies strictly under `root`: a path equal to `root` does not.
fn strictly_under(path: &Path, root: &str) -> bool {
  path.strip_prefix(root).is_ok_and(|rest| rest.components().next().is_some())
}

/// Whether `path` is `root` or lies under it.
fn within(path: &Path, root: &str) -> bool {
  path.starts_with(root)
}

/// The absolute path that `word` names in `dir`, with `~` expanded and `.` and `..` folded. `None` when the word has an
/// expansion, since the path it names is not known.
pub(super) fn absolute(word: &str, dir: &str) -> Option<String> {
  if word.is_empty() || word.contains(['$', SUBSTITUTION]) {
    return None;
  }
  let joined = if word.starts_with('/') || word.starts_with('~') {
    word.to_string()
  } else {
    format!("{dir}/{word}")
  };
  let expanded = paths::expanduser(&joined);
  expanded.starts_with('/').then(|| tmp_env::normalize(&expanded))
}

/// Expand home before folding parent components. An unresolved variable keeps the
/// unknown directory that the shell walker uses.
pub(super) fn cd_target(target: Option<&str>, dir: &str) -> String {
  let target = paths::expanduser(target.unwrap_or("~"));
  tmp_env::cd_target(Some(&target), dir)
}

/// The absolute path that a repository variable's value names in `dir`, with `.` and `..` folded. The value keeps its
/// bytes, so a path that is not UTF-8 is not changed. `None` when the value is empty.
pub(super) fn repository_path(value: OsString, dir: &str) -> Option<PathBuf> {
  if value.is_empty() {
    return None;
  }
  let path = Path::new(&value);
  Some(fold(&if path.is_absolute() { path.to_path_buf() } else { Path::new(dir).join(path) }))
}

/// `path` with its `.` components dropped and each `..` removing the component before it.
fn fold(path: &Path) -> PathBuf {
  let mut folded = PathBuf::new();
  for part in path.components() {
    match part {
      Component::ParentDir => {
        folded.pop();
      }
      Component::CurDir => {}
      other => folded.push(other),
    }
  }
  folded
}

/// The text of a value that a command splices into a word. A value that is not UTF-8 cannot be spliced, so the command
/// cannot be read, and the error names the variable.
pub(super) fn utf8(name: &str, value: OsString) -> Result<String, String> {
  value
    .into_string()
    .map_err(|raw| format!("${name} is not UTF-8 ({raw:?}), so the command cannot be read"))
}

/// One simple command after its wrappers: the environment it runs with, its words, the directory it runs in, and each
/// stage of its words before a wrapper removed the words of its options, such as the `uv run` before its command.
pub(super) struct Run {
  pub env: Vec<(String, String)>,
  pub argv: Vec<String>,
  pub dir: String,
  pub stages: Vec<Vec<String>>,
  /// Whether this command runs under `charliebot compile-run`, including inside the shell text it starts.
  pub compile_run: bool,
}

/// The process environment's value of `name`, or `None` when it is unset. The value keeps its bytes. The rules pass it to
/// `runs`, so a test gives its own values.
pub(super) fn process_env(name: &str) -> Option<OsString> {
  std::env::var_os(name)
}

/// The simple commands of `text` run from `dir`, in order, with each shell text they run included. A `cd` moves the
/// directory for the commands after it, and an `export` sets its variables for them too. The words of each command
/// have their `$NAME` and `${NAME}` references replaced by the value the shell gives them: an assignment earlier in
/// `text`, then `process_env`. A reference with no value stays as written, so the path it forms is not known. A value
/// that is not UTF-8 is an error, since it cannot be spliced into a word.
pub(super) fn runs(
  text: &str,
  dir: &str,
  process_env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Vec<Run>, String> {
  runs_in(text, dir, process_env, false)
}

/// `runs`, with whether the text itself already runs under `compile-run`.
fn runs_in(
  text: &str,
  dir: &str,
  process_env: &dyn Fn(&str) -> Option<OsString>,
  under_compile_run: bool,
) -> Result<Vec<Run>, String> {
  let mut found = Vec::new();
  // The variables the text assigns before each command: a bare `NAME=value` and an `export` both set them.
  let mut assigned: Vec<(String, String)> = Vec::new();
  // The variables that `export` sets, which the commands after it run with.
  let mut exported: Vec<(String, String)> = Vec::new();
  words::each_command_in_dir::<()>(text, dir, |command, dir| {
    let invocation = words::unwrap(&command.words)?;
    let here = dir.clone();
    let value =
      |name: &str| lookup(&assigned, name).map(OsString::from).or_else(|| process_env(name));
    let argv = expand_all(&invocation.argv, &value)?;
    let chdir = expand_all(&invocation.chdir, &value)?;
    let prefix = invocation
      .env
      .iter()
      .map(|(name, word)| Ok((name.clone(), expand(word, &value)?)))
      .collect::<Result<Vec<(String, String)>, String>>()?;
    let stages = invocation
      .stages
      .iter()
      .map(|stage| expand_all(stage, &value))
      .collect::<Result<Vec<_>, _>>()?;
    let command_dir = chdir.iter().fold(here.clone(), |dir, target| cd_target(Some(target), &dir));
    let compile_run = under_compile_run
      || invocation.stages.iter().any(|stage| {
        stage.first().is_some_and(|word| base_name(word) == BINARY_NAME)
          && stage.get(1).is_some_and(|word| word == words::COMPILE_RUN)
      });
    let exports = words::export_assignments(&argv);
    assigned.extend(exports.iter().cloned());
    exported.extend(exports);
    if argv.is_empty() {
      // A command of bare assignments sets shell variables only: they are not in the environment of a later command.
      assigned.extend(prefix.iter().cloned());
    }
    let mut env = exported.clone();
    env.extend(prefix);
    if let Some(nested) = words::nested_text(&argv) {
      found.extend(runs_in(&nested, &command_dir, process_env, compile_run)?);
    }
    if argv.first().is_some_and(|first| base_name(first) == "cd") {
      *dir = cd_target(argv.get(1).map(String::as_str), &here);
    }
    found.push(Run { env, argv, dir: command_dir, stages, compile_run });
    Ok(ControlFlow::Continue(()))
  })?;
  Ok(found)
}

/// The value of the last assignment of `name` in `vars`.
fn lookup(vars: &[(String, String)], name: &str) -> Option<String> {
  vars.iter().rev().find(|(set, _)| set == name).map(|(_, value)| value.clone())
}

/// `words` with each word expanded by `expand`.
fn expand_all<'a>(
  words: impl IntoIterator<Item = &'a String>,
  value: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Vec<String>, String> {
  words.into_iter().map(|word| expand(word, value)).collect()
}

/// `word` with each `$NAME` and `${NAME}` replaced by `value(NAME)`. A reference that `value` does not give stays as
/// written. A value that is not UTF-8 is an error.
fn expand(word: &str, value: &dyn Fn(&str) -> Option<OsString>) -> Result<String, String> {
  let mut out = String::new();
  let mut rest = word;
  while let Some(at) = rest.find('$') {
    out.push_str(&rest[..at]);
    let tail = &rest[at + 1..];
    let (name, consumed) = match tail.strip_prefix('{') {
      Some(braced) => match braced.find('}') {
        Some(end) => (&braced[..end], end + 2),
        None => {
          out.push_str(&rest[at..]);
          return Ok(out);
        }
      },
      None => {
        let end = tail.find(|c: char| c != '_' && !c.is_ascii_alphanumeric()).unwrap_or(tail.len());
        (&tail[..end], end)
      }
    };
    match (!name.is_empty()).then(|| value(name)).flatten() {
      Some(found) => out.push_str(&utf8(name, found)?),
      None => out.push_str(&rest[at..at + 1 + consumed]),
    }
    rest = &rest[at + 1 + consumed..];
  }
  out.push_str(rest);
  Ok(out)
}
