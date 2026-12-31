//! The delete guard: refuses a Bash command that deletes files it did not name, by pattern, by age or as a whole folder.
//!
//! A wildcard delete under `/tmp` or `/var/tmp` removes files the command did not name:
//! `rm -rf /tmp/*`, `find /tmp -name '*.log' -delete` and `find /tmp -exec rm {} +` each reach entries no one
//! chose. The same delete that starts at a shared folder (see `shared`), the home folder included, reaches other
//! sessions' files. An exact removal of a named path stays allowed — `rm -rf /tmp/synthetic-venv` deletes only what it names.
//! A recursive `rm` of a whole folder (see `Host::is_whole`), such as the temporary root itself, is refused: that name
//! covers files of others.
//!
//! The guard reads the command the way the shell does, with the same helpers as `tmp_env`: wrappers are removed,
//! `--` tails and nested shell texts are read as the commands they run, and `cd` moves the directory that relative
//! paths resolve against. It also reads a local script that the command starts, and follows a variable that
//! the text sets to a fixed value. A word that the text does not fix names no known path.
//!
//! A delete typed out in the command is refused anywhere below a temporary root. A delete that the guard reads through
//! a variable or a shell script is refused only when it starts at a shared folder, so an agent's own folder below one
//! stays free to clean up.

mod shared;
#[cfg(test)]
mod shared_tests;

use std::ops::ControlFlow;

use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::paths::HOME_ENV;
use charliebot_core::ssh::SSH_PROGRAM;

use self::shared::{Host, TMP_ROOTS};
use super::command::{self as words, base_name, ssh_call};
use super::params::{Params, shell_text_args};
use super::tmp_env::{cd_target, option_texts, resolve};
use super::vars::Vars;
use super::written::Written;
use crate::commands::shell_lexer::{self, Command, SUBSTITUTION};

/// The home directory a remote shell starts in; a directory the guard cannot resolve is read as there.
const HOME_DIR: &str = "~";

/// The refusal for a Bash command that deletes where it must not, or `None` when the command runs.
/// `cwd` is the hook's working directory. A command the guard cannot read is refused.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  refusal_on(&Host::of_process(), command, cwd)
}

fn refusal_on(host: &Host<'_>, command: &str, cwd: &str) -> Option<String> {
  let mut guard = Guard { host, written: Written::default() };
  match guard.check_text(command, Shell::at(cwd), false) {
    Ok(refusal) => refusal,
    Err(error) => {
      Some(format!("tmp_delete guard could not check this command, so it refuses it: {error}"))
    }
  }
}

fn pattern_refusal(path: &str) -> String {
  format!(
    "This command deletes by wildcard or age in {path}, which holds files of other sessions. Such a delete removes \
     entries the command did not name; delete the exact paths instead. For a disk clean-up, delete what \
     `charliebot disk-sweep list` selects."
  )
}

fn whole_refusal(path: &str) -> String {
  format!(
    "This command removes {path} as a whole. It holds files that this run did not make. List the folder on the same \
     host, then delete by full name only what this run created."
  )
}

/// How a command deletes its operands.
#[derive(Clone, Copy)]
enum Delete {
  /// `find` with an action that deletes: each operand is a root that it deletes in.
  Find,
  /// `rm`, which deletes by pattern through a glob, and a whole folder with a recursive option.
  Rm { recursive: bool },
}

/// What the guard knows of one shell scope.
#[derive(Clone)]
struct Shell {
  dir: String,
  /// Whether `dir` is where the commands run. After a `cd` to a path the text does not fix it is not.
  dir_known: bool,
  /// Whether `dir` came from a variable, so that a relative operand is not typed out.
  dir_from_variable: bool,
  /// `dir`, `dir_known` and `dir_from_variable` before the last `cd`, which `cd -` returns to.
  previous: (String, bool, bool),
  vars: Vars,
}

impl Shell {
  fn at(dir: &str) -> Shell {
    Shell {
      dir: dir.to_string(),
      dir_known: true,
      dir_from_variable: false,
      previous: (HOME_DIR.to_string(), false, false),
      vars: Vars::default(),
    }
  }

  /// The shell of a child process: the same directory, and the exported variables.
  fn child(&self) -> Shell {
    Shell { vars: self.vars.exported(), ..self.clone() }
  }

  fn cd(&mut self, target: Option<&str>, quoted: bool, home: &str) {
    let before = (self.dir.clone(), self.dir_known, self.dir_from_variable);
    let before = std::mem::replace(&mut self.previous, before);
    if target == Some("-") {
      (self.dir, self.dir_known, self.dir_from_variable) = before;
      return;
    }
    // A `HOME` that the text set moves where `cd` and `cd ~` go.
    let from_home = self
      .vars
      .sets(HOME_ENV)
      .then(|| target.map_or_else(|| Some("${HOME}".to_string()), tilde_as_home))
      .flatten();
    let (target, quoted) = match (&from_home, target) {
      (Some(word), _) => (word.as_str(), true),
      (None, Some(word)) => (word, quoted),
      (None, None) => {
        (self.dir, self.dir_known, self.dir_from_variable) = (HOME_DIR.to_string(), true, false);
        return;
      }
    };
    let values = self.vars.expand(target, quoted, home);
    let [value] = values.as_slice() else {
      (self.dir, self.dir_known) = (HOME_DIR.to_string(), false);
      return;
    };
    let anchored = value.starts_with(['/', '~']);
    self.dir = cd_target(Some(value), &self.dir);
    self.dir_known |= anchored;
    self.dir_from_variable = target.contains('$') || (self.dir_from_variable && !anchored);
  }
}

struct Guard<'a, 'h> {
  host: &'a Host<'h>,
  written: Written,
}

impl Guard<'_, '_> {
  /// The refusal for the first refused command of `text`, if any. `scripted` marks the text of a shell script.
  fn check_text(
    &mut self,
    text: &str,
    mut shell: Shell,
    scripted: bool,
  ) -> Result<Option<String>, String> {
    if text.contains('$')
      && text.contains(CHARLIEBOT_HOME_ENV)
      && !self.written.is_remote()
      && let Some(profile) = self.host.profile()
    {
      shell.vars.inherit(CHARLIEBOT_HOME_ENV, profile);
    }
    self.check_commands(shell_lexer::commands(text)?, shell, scripted)
  }

  fn check_commands(
    &mut self,
    commands: Vec<Command>,
    shell: Shell,
    scripted: bool,
  ) -> Result<Option<String>, String> {
    words::each_lexed_command_in_scope(commands, shell, |command, shell| {
      let found = self.check_command(command, shell, scripted)?;
      Ok(found.map_or(ControlFlow::Continue(()), ControlFlow::Break))
    })
  }

  /// The refusal for one simple command, or `None`. `shell` takes what the command changes.
  fn check_command(
    &mut self,
    command: &Command,
    shell: &mut Shell,
    scripted: bool,
  ) -> Result<Option<String>, String> {
    let invocation = words::unwrap(&command.words)?;
    let argv = invocation.argv.as_slice();
    // Whether each word of `argv` had a quoted expansion. A wrapper that rewrites words leaves them unquoted.
    let quoted: Vec<bool> = if command.words.ends_with(argv) {
      command.expansions[command.words.len() - argv.len()..].to_vec()
    } else {
      vec![false; argv.len()]
    };
    let host = self.host;
    let home = &host.home;
    shell.vars.params.at_line(command.line);
    let mut here = shell.clone();
    for target in &invocation.chdir {
      here.cd(Some(target), true, home);
    }
    let file = |word: &str| {
      let values = here.vars.expand(word, true, home);
      let word = values.first().map_or(word, String::as_str);
      resolve(word, &here.dir).map_or_else(|| word.to_string(), |path| self.host.absolute(&path))
    };
    self.written.record(command, argv, &here.vars, file);
    let started = self.written.take_started(command, argv, file);
    shell.vars.apply(&invocation.env, argv, &quoted, home);
    let Some(first) = argv.first() else {
      return Ok(None);
    };
    let name = base_name(first);
    if name == "cd" {
      let quoted = quoted.get(1).copied().unwrap_or(false);
      shell.cd(argv.get(1).map(String::as_str), quoted, home);
      return Ok(None);
    }
    // `pushd DIR` moves as `cd DIR` does. `popd` and the other forms of `pushd` go to a directory of the stack, which
    // the guard does not keep.
    if name == "pushd" || name == "popd" {
      match argv.get(1).filter(|arg| name == "pushd" && !arg.starts_with(['-', '+'])) {
        Some(target) => shell.cd(Some(target), quoted.get(1).copied().unwrap_or(false), home),
        None => (shell.dir, shell.dir_known) = (HOME_DIR.to_string(), false),
      }
      return Ok(None);
    }
    // The arguments that a script or shell text gets from the words of this command, from position `from` on.
    let args = |from: usize| -> Vec<Vec<String>> {
      let words = argv.iter().zip(&quoted).skip(from);
      words.flat_map(|(word, quoted)| here.vars.fields(word, *quoted, home)).collect()
    };
    if let Some(started) = started {
      let mut inner = if started.sourced { here.clone() } else { here.child() };
      // A sourced script without arguments sees those of its caller.
      if !started.sourced || started.args_from < argv.len() {
        inner.vars.params = Params::new(args(started.args_from), started.body());
      }
      inner.vars.merge(started.written_vars());
      inner.vars.set_env(&invocation.env, home);
      let mut found = self.check_text(started.body(), inner, true);
      // A script on disk may use syntax that the guard cannot read. It passes unread, as an
      // unreadable file does; refusing it would block scripts that delete nothing.
      if started.on_disk() {
        found = Ok(found.unwrap_or(None));
      }
      self.written.give_back(started);
      if let Some(refusal) = found? {
        return Ok(Some(refusal));
      }
    }
    let deleted = match name {
      "rm" => self.refused_rm(&argv[1..], &quoted[1..], &here, scripted),
      "find" => self.deleting_find(&argv[1..], &quoted[1..], &here, scripted),
      SSH_PROGRAM => self.check_ssh(&argv[1..], command.stdin.as_deref(), scripted)?,
      _ => None,
    };
    if deleted.is_some() {
      return Ok(deleted);
    }
    // These programs take file operands after `--`. Reading them as commands would open ordinary
    // source files as scripts during a search or diff.
    if !matches!(
      name,
      GIT_PROGRAM | "ls" | "cat" | "rg" | "grep" | "head" | "tail" | "sed" | "wc" | "rm" | "find"
    ) && let Some(index) = argv.iter().position(|arg| arg == "--")
      && index + 1 < argv.len()
    {
      let tail = Command {
        words: argv[index + 1..].to_vec(),
        expansions: quoted[index + 1..].to_vec(),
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
      if let Some(refusal) = self.check_command(&tail, &mut here.clone(), scripted)? {
        return Ok(Some(refusal));
      }
    }
    // A text that the outer shell expands sees every variable; `eval` runs in the outer shell itself.
    let expanded = command.expansions.iter().any(|quoted| *quoted);
    let mut inner = if name == "eval" || expanded { here.clone() } else { here.child() };
    // The command's own assignments reach a text that the outer shell does not expand. `quoted` covers the words after
    // those assignments, so an expansion inside one does not count.
    if !quoted.iter().any(|quoted| *quoted) {
      inner.vars.set_env(&invocation.env, home);
    }
    // The outer shell fills `$1` of a text that it expands, so its own arguments stay.
    let outer_fills = |expands: bool| expands && here.vars.params.args().is_some();
    let mut texts: Vec<(String, Shell)> =
      option_texts(argv).into_iter().map(|text| (text.to_string(), inner.clone())).collect();
    if let Some(text) = words::nested_text(argv) {
      let mut shell = inner.clone();
      if let Some(from) = shell_text_args(argv)
        && !outer_fills(expanded)
      {
        shell.vars.params = Params::new(args(from), &text);
      }
      texts.push((text, shell));
    }
    for (text, inner) in texts {
      if let Some(refusal) = self.check_text(&text, inner, scripted)? {
        return Ok(Some(refusal));
      }
    }
    match command.stdin.as_deref() {
      Some(script) if words::SHELLS.contains(&name) => {
        let mut inner = if command.heredoc_expansions { here.clone() } else { here.child() };
        if !command.heredoc_expansions {
          inner.vars.set_env(&invocation.env, home);
        }
        if let Some(from) = shell_text_args(argv)
          && !outer_fills(command.heredoc_expansions)
        {
          inner.vars.params = Params::new(args(from), script);
        }
        self.check_text(script, inner, scripted)
      }
      _ => Ok(None),
    }
  }

  /// The remote text of one ssh call, read as the command it runs. The remote home is unknown, so a relative operand
  /// resolves against `~`; an absolute operand needs no directory.
  fn check_ssh(
    &mut self,
    args: &[String],
    stdin: Option<&str>,
    scripted: bool,
  ) -> Result<Option<String>, String> {
    let Some((_, remote)) = ssh_call(args)? else {
      return Ok(None);
    };
    let mut commands = shell_lexer::commands(&remote.join(" "))?;
    let mut stdin_attached = false;
    if stdin.is_some() {
      for command in commands.iter_mut().rev() {
        let invocation = words::unwrap(&command.words)?;
        if invocation.argv.first().is_some_and(|name| words::SHELLS.contains(&base_name(name))) {
          command.stdin = stdin.map(str::to_string);
          stdin_attached = true;
          break;
        }
      }
    }
    // The remote host holds none of the files written here.
    let local = std::mem::replace(&mut self.written, Written::remote());
    let mut found = self.check_commands(commands, Shell::at(HOME_DIR), scripted);
    if let (Ok(None), Some(script)) = (&found, stdin.filter(|_| !stdin_attached)) {
      found = self.check_text(script, Shell::at(HOME_DIR), scripted);
    }
    self.written = local;
    found
  }

  /// The refusal for `rm`'s operands, or `None`. Before `--`, a word shaped like an option is one, typed or held by a
  /// variable; every other word is an operand. An option may follow its operand, so all words are read first.
  fn refused_rm(
    &self,
    args: &[String],
    quoted: &[bool],
    shell: &Shell,
    scripted: bool,
  ) -> Option<String> {
    let is_option = |word: &str| word.starts_with('-') && word != "-";
    let mut options_done = false;
    let mut recursive = false;
    let mut operands = Vec::new();
    for (arg, quoted) in args.iter().zip(quoted) {
      if !options_done {
        if arg == "--" {
          options_done = true;
          continue;
        }
        let values = shell.vars.expand(arg, *quoted, &self.host.home);
        if is_option(arg) || (!values.is_empty() && values.iter().all(|value| is_option(value))) {
          recursive |= is_recursive(arg) || values.iter().any(|value| is_recursive(value));
          continue;
        }
      }
      operands.push((arg, *quoted));
    }
    operands.into_iter().find_map(|(arg, quoted)| {
      self.refused_operand(arg, quoted, shell, scripted, Delete::Rm { recursive })
    })
  }

  /// The refusal for what `find` deletes, or `None`. `find` refuses when its expression deletes — `-delete`, or
  /// `-exec`/`-execdir`/`-ok`/`-okdir` running `rm` — and one of its roots is refused. With no root operand `find`
  /// reads `.`, so the command's own directory decides.
  fn deleting_find(
    &self,
    args: &[String],
    quoted: &[bool],
    shell: &Shell,
    scripted: bool,
  ) -> Option<String> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
      let global = matches!(arg.as_str(), "-H" | "-L" | "-P")
        || arg.starts_with("-D")
        || arg.starts_with("-O");
      if !global {
        break;
      }
      index += 1;
    }
    let mut roots = Vec::new();
    while let Some(arg) = args.get(index) {
      if arg.starts_with('-') || arg == "!" || arg == "(" {
        break;
      }
      roots.push((arg.as_str(), quoted[index]));
      index += 1;
    }
    let expression = &args[index..];
    let deletes = expression.iter().any(|arg| arg == "-delete");
    let exec_rm = expression.windows(2).any(|pair| {
      matches!(pair[0].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")
        && base_name(pair[1].as_str()) == "rm"
    });
    if !deletes && !exec_rm {
      return None;
    }
    if roots.is_empty() {
      roots.push((".", false));
    }
    roots
      .into_iter()
      .find_map(|(root, quoted)| self.refused_operand(root, quoted, shell, scripted, Delete::Find))
  }

  /// The refusal for a delete of the operand `word`, or `None`.
  fn refused_operand(
    &self,
    word: &str,
    quoted: bool,
    shell: &Shell,
    scripted: bool,
    delete: Delete,
  ) -> Option<String> {
    if word.contains(SUBSTITUTION) {
      return None;
    }
    let variable = word.contains('$');
    // The shell reads a leading `~` from `$HOME`, which the text may have set. It never splits the result.
    let (word, quoted) =
      tilde_as_home(word).map_or((word.to_string(), quoted), |word| (word, true));
    shell.vars.expand(&word, quoted, &self.host.home).iter().find_map(|value| {
      // An `rm` operand without a glob names one thing, which is refused only as a whole folder removed recursively.
      let exact = matches!(delete, Delete::Rm { .. }) && !has_glob(value);
      // An empty operand names nothing; resolved, it would read as the directory itself.
      if exact && (value.is_empty() || matches!(delete, Delete::Rm { recursive: false })) {
        return None;
      }
      // `xargs -I{}` puts a name from its input in place of `{}`.
      if value.contains("{}") {
        return None;
      }
      let anchored = value.starts_with(['/', '~']);
      if !anchored && !shell.dir_known {
        return None;
      }
      // `~` is expanded before the path is normalized, so that `~/..` names the folder above home.
      let path = resolve(&self.host.absolute(value), &self.host.absolute(&shell.dir))?;
      if exact {
        return self.host.is_whole(&path).then(|| whole_refusal(&path));
      }
      let typed = !scripted && !variable && (anchored || !shell.dir_from_variable);
      if typed && under_tmp(&path) {
        return Some(pattern_refusal(&path));
      }
      let start = start_folder(&path);
      self.host.is_shared(&start, &path).then(|| pattern_refusal(&start))
    })
  }
}

/// `word` with its leading `~` written as `${HOME}`, or `None` when it has no such `~`.
fn tilde_as_home(word: &str) -> Option<String> {
  let rest = word.strip_prefix('~')?;
  (rest.is_empty() || rest.starts_with('/')).then(|| format!("${{HOME}}{rest}"))
}

/// Whether an `rm` option word makes it recursive. GNU `rm` takes any unambiguous start of `--recursive`.
fn is_recursive(word: &str) -> bool {
  match word.strip_prefix("--") {
    Some(long) => !long.is_empty() && "recursive".starts_with(long),
    None => word.starts_with('-') && word.contains(['r', 'R']),
  }
}

/// Whether `word` carries a glob metacharacter: `*`, `?` or a `[` class opener. A literal bracket the shell would not
/// expand still refuses — the guard reads words after dequoting, and an exact removal can spell the path differently.
fn has_glob(word: &str) -> bool {
  word.contains(['*', '?', '['])
}

/// The folder a delete of `path` starts at: the path itself, or what comes before its first glob component.
fn start_folder(path: &str) -> String {
  if !has_glob(path) {
    return path.to_string();
  }
  let parts: Vec<&str> = path.split('/').take_while(|part| !has_glob(part)).collect();
  let folder = parts.join("/");
  if folder.is_empty() && path.starts_with('/') { "/".to_string() } else { folder }
}

fn under_tmp(path: &str) -> bool {
  TMP_ROOTS
    .iter()
    .any(|root| path == *root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/')))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn refused(command: &str) -> bool {
    refusal(command, "/home/user").is_some()
  }

  fn refused_in(command: &str, cwd: &str) -> bool {
    refusal(command, cwd).is_some()
  }

  #[test]
  fn exact_removals_under_tmpfs_pass() {
    assert!(!refused("rm -rf /tmp/synthetic-venv"));
    assert!(!refused("rm /tmp/a.log /tmp/b.log"));
    assert!(refused("rm -rf /tmp"));
    assert!(!refused("find /tmp/synthetic-venv -maxdepth 2 -name python"));
    assert!(!refused("rm -rf ./scratch/*"));
    assert!(!refused("rm -rf ~/scripts/20250101_x/*"));
  }

  #[test]
  fn wildcard_removals_under_tmpfs_refuse() {
    assert!(refused("rm -rf /tmp/*"));
    assert!(refused("rm -f /tmp/*.log"));
    assert!(refused("rm -rf /tmp/a*/b"));
    assert!(refused("rm /tmp/file?.txt"));
    assert!(refused("rm -rf /tmp/[abc]x"));
    assert!(refused("rm -rf /var/tmp/build-*"));
    assert!(!refused("rm -rf /dev/shm/*"));
    assert!(!refused("rm -rf /run/shm/*"));
  }

  #[test]
  fn wildcard_removals_outside_tmpfs_pass() {
    assert!(!refused("rm -rf /home/user/scratch/*"));
    assert!(!refused("rm -rf ./build/*"));
    assert!(!refused("rm -rf /var/tmp2/*"));
    assert!(!refused("rm -rf /tmpx/*"));
  }

  #[test]
  fn relative_operands_resolve_against_the_tracked_directory() {
    assert!(refused("cd /tmp && rm -rf *"));
    assert!(refused("cd /tmp/sub && rm -f *.log"));
    assert!(refused("cd /'tmp' && rm -rf *"));
    assert!(!refused("cd /home/user && rm -rf *"));
    assert!(refused_in("rm -rf *", "/tmp"));
    assert!(!refused_in("rm -rf *", "/home/user"));
    assert!(refused("cd /tmp && find . -name '*.log' -delete"));
    assert!(refused_in("find -delete", "/tmp"));
  }

  #[test]
  fn find_delete_forms_refuse() {
    assert!(refused("find /tmp -name '*.md' -delete"));
    assert!(refused("find /tmp/logs -type f -exec rm {} +"));
    assert!(refused("find /tmp -execdir rm -rf {} \\;"));
    assert!(refused("find /tmp -ok rm {} \\;"));
    assert!(!refused("find /tmp -name '*.md' -print"));
    assert!(!refused("find /tmp -exec grep x {} +"));
    assert!(!refused("find /home/user/tmp -delete"));
  }

  #[test]
  fn nested_and_wrapped_commands_are_read() {
    assert!(refused("bash -c 'rm -rf /tmp/*'"));
    assert!(refused("env FOO=1 rm -rf /tmp/*"));
    assert!(refused("nice rm /tmp/a*"));
    assert!(refused("ssh host 'rm -rf /tmp/*'"));
    assert!(refused("ssh host bash -s <<'EOF'\nrm -rf /tmp/*\nEOF"));
    assert!(refused("timeout 60 ssh host bash -s <<'EOF'\ncd /tmp\nrm -rf *\nEOF"));
    assert!(refused("ssh host 'cd /tmp && bash -s' <<'EOF'\nrm -rf *\nEOF"));
    assert!(refused("rm -- -rf /tmp/*"));
    assert!(refused("echo $(rm -rf /tmp/*)"));
    assert!(!refused("echo 'rm -rf /tmp/*'"));
  }

  #[test]
  fn unresolvable_words_pass() {
    // A `$` or substitution names no known path, so the operand resolves nowhere the guard can refuse.
    assert!(!refused("rm -rf /tmp/$(echo *)"));
    assert!(!refused("rm -rf $SCRATCH/*"));
  }

  #[test]
  fn a_script_deletes_in_the_folder_its_argument_names() {
    let script = "cat > /tmp/w.sh <<'EOF'\nfind \"$1\" -mtime +3 -delete\nEOF\nbash /tmp/w.sh";
    assert!(refused(&format!("{script} /tmp")));
    assert!(refused("bash -c 'rm -rf \"${1:-/tmp}\"/*' x"));
    assert!(!refused(&format!("{script} /tmp/own-folder")));
    assert!(!refused(&format!("{script} \"$SCRATCH\"")));
    assert!(!refused("bash -c 'rm -rf \"${1:-/tmp}\"/*' x /tmp/own-folder"));
  }
}
