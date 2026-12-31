//! The heavy-scan rule: refuses a scan that reads or walks every session, the home directory or `/` unless it runs
//! through `charliebot scan-run`, which runs one such scan at a time.
//!
//! A heavy scan is a `du` over `/`, `/home`, the home directory, the session store or a parent of it, or the worktree
//! directory; a recursive search or `find` that reaches into every session directory; or a Python or Node program whose
//! text names the session store and enumerates it (`script`). A scan of one session, of a listed few, or of directory
//! names only passes, and so does every command that this rule cannot read or decide.

mod script;
#[cfg(test)]
mod tests;

use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::Path;

use charliebot_core::config::SESSIONS_DIR_NAME;
use charliebot_core::home::{CHARLIEBOT_HOME_ENV, DEFAULT_HOME_DIR_NAME, charliebot_home_dir};
use charliebot_core::running_release::BINARY_NAME;
use charliebot_core::{paths, shell_word};

use self::script::Program;
use super::command::{self as words, SCAN_RUN, base_name};
use super::search_paths::{find_operands_start, is_find_expression_start, search_of};
use super::wildcard::wildcard_matches;
use super::words::names_one_session;
use super::worktree_add;
use crate::commands::hook_io;
use crate::commands::shell_lexer::{self, Command, SUBSTITUTION};

/// The words one of which every heavy scan holds, so that other commands cost no further reading.
const TRIGGERS: &[&str] = &["du", "find", "grep", "rg", "fd", "python", "node", ".py", "js"];

/// The `du` options that take a separate argument.
const DU_ARG_OPTIONS: &[&str] = &[
  "-d",
  "-B",
  "-t",
  "-X",
  "--max-depth",
  "--block-size",
  "--threshold",
  "--exclude",
  "--exclude-from",
  "--time-style",
];

/// The refusal for a command that holds a heavy scan outside `scan-run`, or `None`.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  if !TRIGGERS.iter().any(|trigger| command.contains(trigger)) {
    return None;
  }
  let home = paths::process_home_text().ok()?;
  let charliebot_home = charliebot_home_dir().ok()?.to_str()?.to_string();
  let roots = Roots::new(home, charliebot_home, || worktree_add::configured_root().ok());
  refusal_in(&roots, command, cwd)
}

fn refusal_in(roots: &Roots<'_>, command: &str, cwd: &str) -> Option<String> {
  let commands = shell_lexer::commands(command).ok()?;
  let mut walk = Walk { roots, written: HashMap::new() };
  let what = walk.commands(commands, Shell { dir: Some(cwd.to_string()), vars: HashMap::new() })?;
  Some(format!(
    "This command scans {what}. Heavy scans run one at a time on this host, so run it as:\n\n{}\n\nIt starts when the \
     running scan ends and passes on the command's output and exit code.",
    allowed_form(command)
  ))
}

/// `command` in a form that runs through `scan-run`: a prefix for one simple command, else `bash -c`.
fn allowed_form(command: &str) -> String {
  let command = command.trim();
  let simple = shell_lexer::commands(command).is_ok_and(|commands| {
    commands.len() == 1 && shell_lexer::command_start(&commands[0].words) == Some(0)
  }) && !command.starts_with(['(', '{']);
  if simple {
    format!("{BINARY_NAME} {SCAN_RUN} -- {command}")
  } else {
    format!("{BINARY_NAME} {SCAN_RUN} -- bash -c {}", shell_word::quoted(command))
  }
}

/// The directories that make a scan heavy.
struct Roots<'a> {
  home: String,
  charliebot_home: String,
  /// The session stores, as path components.
  stores: Vec<Vec<String>>,
  worktree: OnceCell<Option<Vec<String>>>,
  worktree_dir: Box<dyn Fn() -> Option<String> + 'a>,
}

impl<'a> Roots<'a> {
  fn new(
    home: String,
    charliebot_home: String,
    worktree_dir: impl Fn() -> Option<String> + 'a,
  ) -> Self {
    let mut stores = vec![components(&format!("{charliebot_home}/{SESSIONS_DIR_NAME}"))];
    let default = components(&format!("{home}/{DEFAULT_HOME_DIR_NAME}/{SESSIONS_DIR_NAME}"));
    if !stores.contains(&default) {
      stores.push(default);
    }
    Roots {
      home,
      charliebot_home,
      stores,
      worktree: OnceCell::new(),
      worktree_dir: Box::new(worktree_dir),
    }
  }

  fn worktree(&self) -> Option<&Vec<String>> {
    self.worktree.get_or_init(|| (self.worktree_dir)().map(|dir| components(&dir))).as_ref()
  }

  /// `word` as an absolute path, or `None` when the text does not fix it.
  fn absolute(&self, word: &str, dir: Option<&str>) -> Option<String> {
    let mut word = word.to_string();
    for (name, value) in
      [(paths::HOME_ENV, &self.home), (CHARLIEBOT_HOME_ENV, &self.charliebot_home)]
    {
      for form in [format!("${{{name}}}"), format!("${name}")] {
        if let Some(rest) = word.strip_prefix(&form)
          && (rest.is_empty() || rest.starts_with('/'))
        {
          word = format!("{value}{rest}");
        }
      }
    }
    word = paths::expanduser_under(&word, Some(Path::new(&self.home)))
      .expect("a home is supplied")
      .to_string_lossy()
      .into_owned();
    if word.contains(['$', SUBSTITUTION, '~']) {
      return None;
    }
    hook_io::absolute_file_path(&word, dir)
  }
}

fn components(path: &str) -> Vec<String> {
  path.split('/').filter(|part| !part.is_empty()).map(str::to_string).collect()
}

fn is_wild(part: &str) -> bool {
  part.contains(['*', '?', '['])
}

/// Whether a wildcard component takes every entry of its directory.
fn takes_all(part: &str) -> bool {
  matches!(part, "*" | "**" | ".*" | ".[!.]*")
}

/// How `path` reaches every session directory: the number of levels below the path at which the session directories
/// lie, `-1` for a wildcard over them. `None` when the path holds no scan of every session. A wildcard component
/// matches the store's component when the pattern can; the session component spans the sessions unless its literal
/// prefix names one.
fn reach(roots: &Roots<'_>, path: &str) -> Option<isize> {
  let parts = components(path);
  roots.stores.iter().find_map(|store| {
    let parents_match = parts.iter().zip(store).all(|(part, stored)| {
      part == stored || (is_wild(part) && (takes_all(part) || wildcard_matches(part, stored)))
    });
    if !parents_match {
      return None;
    }
    let depth = store.len() as isize - parts.len() as isize;
    let Some(session) = parts.get(store.len()) else {
      return Some(depth);
    };
    // A literal file name under the session wildcard is one file of each session, not its tree.
    let names_file =
      parts[store.len() + 1..].last().is_some_and(|last| !is_wild(last) && last.contains('.'));
    (is_wild(session) && !names_one_session(session) && !names_file).then_some(depth)
  })
}

/// Whether `du` over `path` is heavy: `/`, `/home`, the home directory, the store or a parent of it, or the worktree
/// directory.
fn du_is_heavy(roots: &Roots<'_>, path: &str) -> bool {
  if reach(roots, path).is_some() {
    return true;
  }
  let parts = components(path);
  let whole = |root: &[String]| {
    let every_entry =
      parts.len() == root.len() + 1 && parts.starts_with(root) && takes_all(&parts[root.len()]);
    root.starts_with(&parts) || every_entry
  };
  if whole(&components(&roots.home)) {
    return true;
  }
  let Some(worktree) = roots.worktree() else {
    return false;
  };
  // `<worktree_dir>/charliebot-task-*` takes every task's worktree; a pattern with a task's digits takes few.
  let many = parts.len() == worktree.len() + 1
    && parts.starts_with(worktree)
    && parts.last().is_some_and(|last| is_wild(last) && !last.chars().any(|c| c.is_ascii_digit()));
  many || whole(worktree)
}

/// What the rule knows of one shell scope. `dir` is `None` after a `cd` that the text does not fix.
#[derive(Clone)]
struct Shell {
  dir: Option<String>,
  vars: HashMap<String, String>,
}

struct Walk<'a, 'r> {
  roots: &'a Roots<'r>,
  /// The files that the command writes with a heredoc, by path.
  written: HashMap<String, String>,
}

impl Walk<'_, '_> {
  /// What the first heavy scan of `commands` reads, or `None`.
  fn commands(&mut self, commands: Vec<Command>, shell: Shell) -> Option<&'static str> {
    words::each_lexed_command_in_scope(commands, shell, |command, shell| {
      Ok(self.command(command, shell).map_or(ControlFlow::Continue(()), ControlFlow::Break))
    })
    .ok()
    .flatten()
  }

  fn text(&mut self, text: &str, shell: Shell) -> Option<&'static str> {
    self.commands(shell_lexer::commands(text).ok()?, shell)
  }

  fn command(&mut self, command: &Command, shell: &mut Shell) -> Option<&'static str> {
    let invocation = words::unwrap(&command.words).ok()?;
    // Everything that `scan-run` runs takes its turn already.
    if invocation.stages.iter().any(|stage| {
      base_name(&stage[0]) == BINARY_NAME && stage.get(1).is_some_and(|word| word == SCAN_RUN)
    }) {
      return None;
    }
    let argv: Vec<String> = invocation.argv.iter().map(|word| expand(word, &shell.vars)).collect();
    let mut dir = shell.dir.clone();
    for target in &invocation.chdir {
      dir = self.roots.absolute(&expand(target, &shell.vars), dir.as_deref());
    }
    if let Some(body) = &command.stdin {
      let outputs = command.redirects.iter().filter(|redirect| redirect.operator.starts_with('>'));
      for redirect in outputs {
        if let Some(path) = self.roots.absolute(&redirect.target, dir.as_deref()) {
          self.written.insert(path, body.clone());
        }
      }
    }
    let Some(first) = argv.first() else {
      for (name, value) in &invocation.env {
        let value = expand(value, &shell.vars);
        shell.vars.insert(name.clone(), value);
      }
      return None;
    };
    let name = base_name(first);
    let args = &argv[1..];
    if name == "cd" {
      shell.dir = match args.iter().find(|arg| !arg.starts_with('-')) {
        Some(target) => self.roots.absolute(target, shell.dir.as_deref()),
        None => Some(self.roots.home.clone()),
      };
      return None;
    }
    if let Some(text) = words::nested_text(&argv) {
      return self.text(&text, Shell { dir, ..shell.clone() });
    }
    if words::SHELLS.contains(&name)
      && let Some(script) = &command.stdin
    {
      return self.text(script, Shell { dir, ..shell.clone() });
    }
    let dir = dir.as_deref();
    match name {
      "du" => self.du(args, dir, &invocation.stages),
      "find" => self.find(args, dir),
      "grep" | "egrep" | "fgrep" | "rg" | "fd" => self.search(name, args, command, dir),
      _ => self.program(&argv, command, dir),
    }
  }

  fn du(&self, args: &[String], dir: Option<&str>, stages: &[Vec<String>]) -> Option<&'static str> {
    let mut operands = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
      if arg.starts_with("--files0-from") || arg == "--help" {
        return None;
      }
      if DU_ARG_OPTIONS.contains(&arg.as_str()) {
        rest.next();
      } else if !arg.starts_with('-') {
        operands.push(arg.as_str());
      }
    }
    // Under `xargs` the operands come from standard input.
    let fed =
      stages.iter().any(|stage| stage.first().is_some_and(|word| base_name(word) == "xargs"));
    if operands.is_empty() && !fed {
      operands.push(".");
    }
    operands
      .iter()
      .filter_map(|operand| self.roots.absolute(operand, dir))
      .any(|path| du_is_heavy(self.roots, &path))
      .then_some(
        "a whole tree with `du` (the session store, the home directory, `/` or the worktree directory)",
      )
  }

  fn find(&self, args: &[String], dir: Option<&str>) -> Option<&'static str> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let start = find_operands_start(&words);
    let mut starts: Vec<&str> =
      words[start..].iter().copied().take_while(|word| !is_find_expression_start(word)).collect();
    if starts.is_empty() {
      starts.push(".");
    }
    if words.contains(&"-prune") && words.iter().any(|word| word.contains(SESSIONS_DIR_NAME)) {
      return None;
    }
    let max_depth = words
      .iter()
      .position(|word| *word == "-maxdepth")
      .and_then(|at| words.get(at + 1))
      .and_then(|depth| depth.parse::<isize>().ok());
    self.walks_sessions(&starts, dir, max_depth)
  }

  fn search(
    &self,
    name: &str,
    args: &[String],
    command: &Command,
    dir: Option<&str>,
  ) -> Option<&'static str> {
    let search = search_of(name, args)?;
    let fed = command.piped
      || command.stdin.is_some()
      || command.redirects.iter().any(|redirect| redirect.operator == "<");
    let mut starts: Vec<&str> = search.paths.iter().map(String::as_str).collect();
    if starts.is_empty() {
      if name == "rg" && fed {
        return None;
      }
      starts.push(".");
    }
    let excluded = search.values.iter().any(|(option, value)| {
      value.contains(SESSIONS_DIR_NAME)
        && (matches!(option.as_str(), "--exclude-dir" | "--exclude" | "-E")
          || (matches!(option.as_str(), "-g" | "--glob" | "--iglob") && value.starts_with('!')))
    });
    if excluded {
      return None;
    }
    // `-d` is a depth for rg and fd, and an action for grep.
    let max_depth = search
      .values
      .iter()
      .find(|(option, _)| matches!(option.as_str(), "--max-depth" | "-d" | "--exact-depth"))
      .filter(|_| matches!(name, "rg" | "fd"))
      .and_then(|(_, depth)| depth.parse::<isize>().ok());
    self.walks_sessions(&starts, dir, max_depth)
  }

  /// Whether a walk from one of `starts` lists the content of every session directory. A depth that stops at the
  /// session directories reads only their names.
  fn walks_sessions(
    &self,
    starts: &[&str],
    dir: Option<&str>,
    max_depth: Option<isize>,
  ) -> Option<&'static str> {
    starts
      .iter()
      .filter_map(|start| self.roots.absolute(start, dir))
      .filter_map(|path| reach(self.roots, &path))
      .any(|depth| max_depth.is_none_or(|limit| limit >= depth + 2))
      .then_some("every session of the session store")
  }

  fn program(&self, argv: &[String], command: &Command, dir: Option<&str>) -> Option<&'static str> {
    let scans = match script::program(argv, command.stdin.as_deref())? {
      Program::Text(text) => script::text_scans_store(&text),
      Program::File(language, file) => {
        let path = self.roots.absolute(&file, dir)?;
        match self.written.get(&path) {
          Some(text) => script::text_scans_store(text),
          None => script::file_scans_store(language, path.as_ref()),
        }
      }
    };
    scans.then_some("the session store from a program")
  }
}

/// `word` with each `$NAME` or `${NAME}` that the text set to a literal value replaced.
fn expand(word: &str, vars: &HashMap<String, String>) -> String {
  if !word.contains('$') {
    return word.to_string();
  }
  // The longest name goes first, so `$S` does not cut `$SESSIONS`.
  let mut names: Vec<&String> = vars.keys().collect();
  names.sort_by_key(|name| Reverse(name.len()));
  names.iter().fold(word.to_string(), |word, name| {
    word.replace(&format!("${{{name}}}"), &vars[*name]).replace(&format!("${name}"), &vars[*name])
  })
}
