//! The text of a file that a command only writes, for the wait guard.
//!
//! `without_written_bodies` removes a heredoc body that `cat` or `tee` writes to a file, when nothing in the command
//! can run that file. The test is on every command of the text, not on the file's name: each one must be in
//! `NON_RUNNERS`, whose commands run no file and no argument. Any other command, such as a shell, `./file`, `source`,
//! `git` or a test runner, keeps every body, and so does a text that the shared reader cannot settle.

use std::borrow::Cow;

use super::shell_lexer::{Bodies, Command, command_start, is_assignment, lex};

/// The commands that run no file and no argument. A name with a directory is not in the list: it may be the written
/// file itself. Bash printf can change PATH with -v or %n, so a later name can run the file.
const NON_RUNNERS: &[&str] = &[
  "[",
  "basename",
  "cat",
  "cd",
  "chmod",
  "cmp",
  "cp",
  "date",
  "diff",
  "dirname",
  "echo",
  "grep",
  "head",
  "ln",
  "ls",
  "md5sum",
  "mkdir",
  "mv",
  "pwd",
  "rm",
  "set",
  "sha256sum",
  "sleep",
  "stat",
  "tail",
  "tee",
  "test",
  "touch",
  "true",
  "wc",
];

/// `command` without each heredoc body that it only writes to a file.
pub fn without_written_bodies(command: &str) -> Cow<'_, str> {
  // The reader can misplace a heredoc after these: it takes `$'...'` as a `$` and a single-quoted run, it does not
  // read `$[...]` as arithmetic, and a continuation after `$` or `(` can split a form that bash joins, such as `$((`.
  let misread = ["$'", "$[", "$\\\n", "(\\\n"];
  if !command.contains("<<") || misread.iter().any(|form| command.contains(form)) {
    return Cow::Borrowed(command);
  }
  let Ok(lexed) = lex(command, 1, Bodies::Data) else {
    return Cow::Borrowed(command);
  };
  let commands = lexed.commands;
  // An expansion in an unquoted body runs when the shell writes the file.
  if lexed.saw_case || !commands.iter().all(|one| cannot_run(one) && !one.heredoc_expansions) {
    return Cow::Borrowed(command);
  }
  let written: Vec<_> = commands
    .iter()
    .enumerate()
    .filter(|(at, one)| {
      matches!(name(one), Some("cat" | "tee"))
        && (writes_a_file(one)
          || commands.get(at + 1).is_some_and(|next| next.piped && writes_a_file(next)))
    })
    .filter_map(|(_, one)| one.heredoc_body.clone())
    .collect();
  Cow::Owned(
    command
      .chars()
      .enumerate()
      .filter(|(at, _)| !written.iter().any(|body| body.contains(at)))
      .map(|(_, character)| character)
      .collect(),
  )
}

/// Whether a simple command runs no file and no text it is given. An assignment in front of a command, or one to `PATH`, can change
/// what a name runs.
fn cannot_run(command: &Command) -> bool {
  let words = &command.words;
  // A substitution that the lexer keeps as text was quoted, and `test -v` still runs one in a subscript.
  if words.iter().any(|word| word.contains("$(") || word.contains('`')) {
    return false;
  }
  match command_start(words) {
    Some(start) => {
      NON_RUNNERS.contains(&words[start].as_str())
        && !words[..start].iter().any(|word| is_assignment(word))
    }
    None => !words.iter().any(|word| word.starts_with("PATH=")),
  }
}

fn name(command: &Command) -> Option<&str> {
  command_start(&command.words).map(|start| command.words[start].as_str())
}

/// Whether a `cat` redirects its output to a file, or a `tee` names one.
fn writes_a_file(command: &Command) -> bool {
  match name(command) {
    Some("cat") => command.redirects.iter().any(|redirect| {
      matches!(redirect.operator.as_str(), ">" | ">>" | ">|" | "&>" | "&>>")
        && !redirect.target.starts_with('&')
    }),
    Some("tee") => command.words.iter().skip(1).any(|word| !word.starts_with('-')),
    _ => false,
  }
}
