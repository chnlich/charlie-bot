//! The tmp wildcard-delete guard: refuses a Bash command that deletes by wildcard under a tmpfs root.
//!
//! A wildcard delete under `/tmp` or `/var/tmp` removes files the command did not name:
//! `rm -rf /tmp/*`, `find /tmp -name '*.log' -delete` and `find /tmp -exec rm {} +` each reach entries no one
//! chose. An exact removal of a named path stays allowed — `rm -rf /tmp/synthetic-venv` deletes only what it names.
//!
//! The guard reads the command the way the shell does, with the same helpers as `tmp_env`: wrappers are removed,
//! `--` tails and nested shell texts are read as the commands they run, and `cd` moves the directory that relative
//! paths resolve against. A word with an unexpanded `$` or a substitution names no known path, so a relative operand
//! of `rm` or `find` resolves against the tracked directory only.

use std::ops::ControlFlow;

use charliebot_core::ssh::SSH_PROGRAM;

use super::command::{self as words, base_name, ssh_call};
use super::tmp_env::{cd_target, resolve};
use crate::commands::shell_lexer::{self, Command};

/// The temporary roots a wildcard delete must not reach.
const TMPFS_ROOTS: &[&str] = &["/tmp", "/var/tmp"];

/// The home directory a remote shell starts in; a directory the guard cannot resolve is read as there.
const HOME_DIR: &str = "~";

/// The refusal for a Bash command that wildcard-deletes under a tmpfs root, or `None` when the command runs.
/// `cwd` is the hook's working directory. A command the guard cannot read is refused.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  match check_text(command, cwd) {
    Ok(path) => path.map(|path| refusal_text(&path)),
    Err(error) => {
      Some(format!("tmp_delete guard could not check this command, so it refuses it: {error}"))
    }
  }
}

fn refusal_text(path: &str) -> String {
  format!(
    "This command deletes by wildcard under {path}, a tmpfs path. A wildcard delete removes entries the command \
     did not name; delete the exact paths instead, or move the tree out of the tmpfs root first."
  )
}

/// The tmpfs path that the first refused command of `text` deletes by wildcard under, reading `text` in `dir`.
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
  let Some(first) = argv.first() else {
    return Ok(None);
  };
  let name = base_name(first);
  if name == "cd" {
    *dir = cd_target(argv.get(1).map(String::as_str), &here);
    return Ok(None);
  }
  if name == "rm"
    && let Some(path) = wildcard_rm(&argv[1..], &command_dir)
  {
    return Ok(Some(path));
  } else if name == "find"
    && let Some(path) = deleting_find(&argv[1..], &command_dir)
  {
    return Ok(Some(path));
  } else if name == SSH_PROGRAM
    && let Some(path) = check_ssh(&argv[1..], command.stdin.as_deref())?
  {
    return Ok(Some(path));
  }
  if let Some(index) = argv.iter().position(|arg| arg == "--")
    && index + 1 < argv.len()
  {
    let tail = Command {
      words: argv[index + 1..].to_vec(),
      expansions: vec![false; argv.len() - index - 1],
      redirects: Vec::new(),
      stdin: command.stdin.clone(),
      heredoc_expansions: command.heredoc_expansions,
      scope: command.scope.clone(),
      piped: command.piped,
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

/// The remote text of one ssh call, read as the command it runs. The remote home is unknown, so a relative operand
/// resolves against `~`; an absolute tmpfs operand needs no directory.
fn check_ssh(args: &[String], stdin: Option<&str>) -> Result<Option<String>, String> {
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
  if let Some(path) = words::each_lexed_command_in_dir(commands, HOME_DIR, |command, dir| {
    Ok(check_command(command, dir)?.map_or(ControlFlow::Continue(()), ControlFlow::Break))
  })? {
    return Ok(Some(path));
  }
  match stdin.filter(|_| !stdin_attached) {
    Some(script) => check_text(script, HOME_DIR),
    None => Ok(None),
  }
}

/// The tmpfs path that `rm`'s operands wildcard-delete, or `None`. Every word after `--`, and every word not shaped
/// like an option, is an operand; an operand with a glob metacharacter that resolves under a tmpfs root refuses.
fn wildcard_rm(args: &[String], dir: &str) -> Option<String> {
  let mut options_done = false;
  args.iter().find_map(|arg| {
    if !options_done && arg == "--" {
      options_done = true;
      return None;
    }
    if !options_done && arg.starts_with('-') && arg != "-" {
      return None;
    }
    if has_glob(arg) { tmpfs_path(arg, dir) } else { None }
  })
}

/// Whether `word` carries a glob metacharacter: `*`, `?` or a `[` class opener. A literal bracket the shell would not
/// expand still refuses — the guard reads words after dequoting, and an exact removal can spell the path differently.
fn has_glob(word: &str) -> bool {
  word.contains(['*', '?', '['])
}

/// The tmpfs root that `find` deletes by wildcard under, or `None`. `find` refuses when its expression deletes —
/// `-delete`, or `-exec`/`-execdir`/`-ok`/`-okdir` running `rm` — and one of its roots resolves under a tmpfs root.
/// With no root operand `find` reads `.`, so the command's own directory decides.
fn deleting_find(args: &[String], dir: &str) -> Option<String> {
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    let global =
      matches!(arg.as_str(), "-H" | "-L" | "-P") || arg.starts_with("-D") || arg.starts_with("-O");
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
    roots.push(arg.as_str());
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
    roots.push(".");
  }
  roots.iter().find_map(|root| tmpfs_path(root, dir))
}

/// The `--cmd` and `--command` option texts, in their separate and `=` forms.
fn option_texts(argv: &[String]) -> Vec<&str> {
  let mut texts = Vec::new();
  for (index, arg) in argv.iter().enumerate() {
    if arg == "--cmd" || arg == "--command" {
      texts.extend(argv.get(index + 1).map(String::as_str));
    } else if let Some(text) = arg.strip_prefix("--cmd=").or_else(|| arg.strip_prefix("--command="))
    {
      texts.push(text);
    }
  }
  texts
}

/// The tmpfs path that `word` names in `dir`, when it lies under a tmpfs root. A word with an expansion names no
/// known path.
fn tmpfs_path(word: &str, dir: &str) -> Option<String> {
  resolve(word, dir).filter(|path| under_tmpfs(path))
}

fn under_tmpfs(path: &str) -> bool {
  TMPFS_ROOTS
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
    assert!(!refused("rm -rf /tmp"));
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
}
