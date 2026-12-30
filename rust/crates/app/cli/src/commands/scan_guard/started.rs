//! The walk over the simple commands that a Bash command runs on this host, for the rules that need each command's words
//! and directory. It follows `cd`, `bash -c` and `eval` texts, a shell's stdin, and a script that the command writes and
//! then starts, and it replaces each variable that the text sets to a fixed value, and in a script or `-c` text each
//! argument of the call. The remote text of an ssh call is not
//! read. A command that the shell lexer cannot read gives no commands.

use std::ops::ControlFlow;
use std::path::Path;

use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::paths;

use super::command::{self as words, base_name};
use super::params::{Params, shell_text_args};
use super::tmp_env::normalize;
use super::vars::Vars;
use super::written::Written;
use crate::commands::shell_lexer::{self, Command, SUBSTITUTION};

/// One simple command after its wrappers.
pub(super) struct Call<'a> {
  /// The words, with each fixed variable replaced. A word that the text does not fix stays as written.
  pub argv: &'a [String],
  /// The variables set in front of the command.
  pub env: &'a [(String, String)],
  /// The directory the command runs in, or `None` after a `cd` to a place the text does not fix.
  pub dir: Option<&'a str>,
}

/// The user's home and the profile home, which `$HOME`, `~` and `$CHARLIEBOT_HOME` name.
pub(super) struct Homes {
  pub user: String,
  pub profile: String,
}

/// The absolute path that `word` names in `dir`, with `~` expanded and `.` and `..` folded, or `None` when the text
/// does not fix it.
pub(super) fn absolute(word: &str, dir: Option<&str>, home: &str) -> Option<String> {
  if word.is_empty() || word.contains(['$', SUBSTITUTION]) {
    return None;
  }
  let expanded =
    paths::expanduser_under(word, Some(Path::new(home)))?.to_string_lossy().into_owned();
  let joined = if expanded.starts_with('/') {
    expanded
  } else if expanded.starts_with('~') {
    return None;
  } else {
    format!("{}/{expanded}", dir?)
  };
  joined.starts_with('/').then(|| normalize(&joined))
}

/// The first value that `visit` gives for a command of `text` run from `cwd`.
pub(super) fn find_map<T>(
  text: &str,
  cwd: &str,
  homes: &Homes,
  visit: impl FnMut(&Call<'_>) -> Option<T>,
) -> Option<T> {
  let mut vars = Vars::default();
  vars.set_env(&[(CHARLIEBOT_HOME_ENV.to_string(), homes.profile.clone())], &homes.user);
  let mut walk = Walk { home: &homes.user, written: Written::default(), visit };
  walk.text(text, Shell { dir: Some(cwd.to_string()), vars })
}

/// What the walk knows of one shell scope.
#[derive(Clone)]
struct Shell {
  dir: Option<String>,
  vars: Vars,
}

impl Shell {
  /// The shell of a child process: the same directory, and the exported variables.
  fn child(&self) -> Shell {
    Shell { dir: self.dir.clone(), vars: self.vars.exported() }
  }
}

struct Walk<'h, F> {
  home: &'h str,
  written: Written,
  visit: F,
}

impl<F> Walk<'_, F> {
  fn text<T>(&mut self, text: &str, shell: Shell) -> Option<T>
  where
    F: FnMut(&Call<'_>) -> Option<T>,
  {
    let commands = shell_lexer::commands(text).ok()?;
    words::each_lexed_command_in_scope(commands, shell, |command, shell| {
      Ok(self.command(command, shell).map_or(ControlFlow::Continue(()), ControlFlow::Break))
    })
    .ok()
    .flatten()
  }

  fn command<T>(&mut self, command: &Command, shell: &mut Shell) -> Option<T>
  where
    F: FnMut(&Call<'_>) -> Option<T>,
  {
    let invocation = words::unwrap(&command.words).ok()?;
    let raw = invocation.argv.as_slice();
    // Whether each word had a quoted expansion. A wrapper that rewrites words leaves them unquoted.
    let quoted: Vec<bool> = if command.words.ends_with(raw) {
      command.expansions[command.words.len() - raw.len()..].to_vec()
    } else {
      vec![false; raw.len()]
    };
    let home = self.home;
    shell.vars.params.at_line(command.line);
    let mut here = shell.clone();
    for target in &invocation.chdir {
      here.dir = cd(&here, target, true, home);
    }
    let argv: Vec<String> = raw
      .iter()
      .zip(&quoted)
      .flat_map(|(word, quoted)| {
        let fields = here.vars.fields(word, *quoted, home);
        fields
          .into_iter()
          .flat_map(|values| if values.is_empty() { vec![word.clone()] } else { values })
      })
      .collect();
    let env: Vec<(String, String)> = invocation
      .env
      .iter()
      .map(|(name, word)| {
        let value = here.vars.expand(word, true, home).into_iter().next();
        (name.clone(), value.unwrap_or_else(|| word.clone()))
      })
      .collect();
    let file = |word: &str| {
      let values = here.vars.expand(word, true, home);
      let word = values.first().map_or(word, String::as_str);
      absolute(word, here.dir.as_deref(), home).unwrap_or_else(|| word.to_string())
    };
    self.written.record(command, raw, &here.vars, file);
    let started = self.written.take_started(command, raw, file);
    shell.vars.apply(&invocation.env, raw, &quoted, home);
    let name = base_name(argv.first()?);
    if name == "cd" {
      let index = match raw.get(1).map(String::as_str) {
        Some("--" | "-L" | "-P") => 2,
        _ => 1,
      };
      let target = raw.get(index).map_or("~", String::as_str);
      let dir = cd(shell, target, quoted.get(index).copied().unwrap_or(false), home);
      shell.dir = dir;
      return None;
    }
    // The arguments that a script or shell text gets from the words of this command, from position `from` on.
    let args = |from: usize| -> Vec<Vec<String>> {
      let words = raw.iter().zip(&quoted).skip(from);
      words.flat_map(|(word, quoted)| here.vars.fields(word, *quoted, home)).collect()
    };
    if let Some(started) = started {
      let mut inner = if started.sourced { here.clone() } else { here.child() };
      // A sourced script without arguments sees those of its caller.
      if !started.sourced || started.args_from < raw.len() {
        inner.vars.params = Params::new(args(started.args_from), started.body());
      }
      inner.vars.merge(started.written_vars());
      inner.vars.set_env(&invocation.env, home);
      let found = self.text(started.body(), inner);
      self.written.give_back(started);
      if found.is_some() {
        return found;
      }
    }
    if let Some(found) = (self.visit)(&Call { argv: &argv, env: &env, dir: here.dir.as_deref() }) {
      return Some(found);
    }
    // A text that the outer shell expands sees every variable; `eval` runs in the outer shell itself.
    let expanded = command.expansions.iter().any(|quoted| *quoted);
    let mut inner = if name == "eval" || expanded { here.clone() } else { here.child() };
    if let Some(text) = words::nested_text(raw) {
      // The outer shell fills `$1` of a text that it expands, so its own arguments stay.
      if let Some(from) = shell_text_args(raw)
        && !(expanded && here.vars.params.args().is_some())
      {
        inner.vars.params = Params::new(args(from), &text);
      }
      return self.text(&text, inner);
    }
    match command.stdin.as_deref() {
      Some(script) if words::SHELLS.contains(&name) => {
        let mut inner = if command.heredoc_expansions { here.clone() } else { here.child() };
        if let Some(from) = shell_text_args(raw)
          && !(command.heredoc_expansions && here.vars.params.args().is_some())
        {
          inner.vars.params = Params::new(args(from), script);
        }
        self.text(script, inner)
      }
      _ => None,
    }
  }
}

/// The directory after `cd` to `target` from `shell`. `-` keeps the directory, whose previous one is not tracked.
fn cd(shell: &Shell, target: &str, quoted: bool, home: &str) -> Option<String> {
  if target == "-" {
    return shell.dir.clone();
  }
  let values = shell.vars.expand(target, quoted, home);
  let [value] = values.as_slice() else {
    return None;
  };
  absolute(value, shell.dir.as_deref(), home)
}
