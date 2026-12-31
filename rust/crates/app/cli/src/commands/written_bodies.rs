//! The text that a command only writes or edits, for the wait guard.
//!
//! `without_written_bodies` removes a heredoc body that `cat` or `tee` writes to a file, when nothing in the command
//! can run that file. The test is on every command of the text: each one must be in `NON_RUNNERS`, or be a read-only
//! `git` subcommand or a Python program that only handles text. A body that goes only to note files (`.md`, `.txt`)
//! also goes beside `TEXT_TAKERS`, `NOTE_TOOLS` and a `for` header. Any other command, such as a shell, `./file`,
//! `source`, `git commit` or a test runner, keeps every body, and so does a text that the shared reader cannot settle.
//!
//! It also removes string literals from a Python program that starts no process (`python_text`), which `python3` reads
//! from a heredoc or which a heredoc writes to a `.py` file. When nothing in the command can run a file, every literal
//! goes. Otherwise the command may run what the program writes, so a literal goes only when its text alone is no wait,
//! and no literal of a program goes when one holds part of a shell loop.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::OnceLock;

use charliebot_core::gh::GH_PROGRAM;
use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::running_release::BINARY_NAME;
use fancy_regex::Regex;

use super::python_text::{Program, text_only_program};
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

/// The `git` subcommands that only read.
const GIT_READERS: &[&[&str]] = &[
  &[GIT_PROGRAM, "diff"],
  &[GIT_PROGRAM, "log"],
  &[GIT_PROGRAM, "show"],
  &[GIT_PROGRAM, "status"],
];

/// A name of git's own directory or config, where a written hook or setting runs under a `GIT_READERS` subcommand.
const GIT_OWN_FILES: &str = r"\.git(?![A-Za-z0-9_-])|gitconfig|\bgit/config\b";

/// The subcommands that take a note file as data.
const TEXT_TAKERS: &[&[&str]] = &[
  &[BINARY_NAME, "memory", "add"],
  &[BINARY_NAME, "session", "send"],
  &[BINARY_NAME, "session", "tree"],
  &[BINARY_NAME, "web", "status", "set"],
  &[GH_PROGRAM, "pr", "checks"],
  &[GH_PROGRAM, "pr", "comment"],
  &[GH_PROGRAM, "pr", "create"],
  &[GH_PROGRAM, "pr", "edit"],
  &[GH_PROGRAM, "pr", "list"],
  &[GH_PROGRAM, "pr", "view"],
];

/// The filters that run nothing, allowed beside a note file.
const NOTE_TOOLS: &[&str] = &["cut", "tr"];

const PYTHONS: &[&str] = &["python", "python3"];

/// A Python program in a heredoc body that only handles text.
struct PythonBody {
  program: Program,
  body: Range<usize>,
  /// The index of the command that runs it: the one that reads it on stdin, or the `python3 file.py` right after the
  /// `cat` that writes it. `None` for a written file that no such command runs.
  run_by: Option<usize>,
}

/// `command` without the text that it only writes or edits. `no_wait` tells whether a text, run as a command, waits too
/// little to contribute to a loop.
pub fn without_written_bodies(command: &str, no_wait: impl Fn(&str) -> bool) -> Cow<'_, str> {
  // The reader can misplace a heredoc after these: it takes `$'...'` as a `$` and a single-quoted run, it does not
  // read `$[...]` as arithmetic, and a continuation after `$` or `(` can split a form that bash joins, such as `$((`.
  let misread = ["$'", "$[", "$\\\n", "(\\\n"];
  if !command.contains("<<") || misread.iter().any(|form| command.contains(form)) {
    return Cow::Borrowed(command);
  }
  let Ok(lexed) = lex(command, 1, Bodies::Data) else {
    return Cow::Borrowed(command);
  };
  if lexed.saw_case {
    return Cow::Borrowed(command);
  }
  let commands = lexed.commands;
  let characters: Vec<char> = command.chars().collect();
  let programs = python_bodies(command, &characters, &commands);
  // An expansion in an unquoted body runs when the shell writes the file.
  let all_commands = |allowed: fn(&Command) -> bool| {
    commands.iter().enumerate().all(|(at, one)| {
      !one.heredoc_expansions
        && (allowed(one) || programs.iter().any(|python| python.run_by == Some(at)))
    })
  };
  let git_may_run_it = commands.iter().any(reads_with_git)
    && Regex::new(GIT_OWN_FILES)
      .expect("git file pattern is valid")
      .is_match(command)
      .unwrap_or(true);
  let runs_nothing = !git_may_run_it && all_commands(cannot_run);
  let runs_no_note = runs_nothing || !git_may_run_it && all_commands(cannot_run_a_note);
  let mut removed: Vec<Range<usize>> = Vec::new();
  if runs_no_note {
    removed.extend(
      commands
        .iter()
        .enumerate()
        .filter(|(at, one)| {
          let next = commands.get(at + 1).filter(|next| next.piped);
          matches!(name(one), Some("cat" | "tee"))
            && (writes_a_file(one) || next.is_some_and(writes_a_file))
            && (runs_nothing || writes_only_notes(one) && next.is_none_or(writes_only_notes))
        })
        .filter_map(|(_, one)| one.heredoc_body.clone())
        // A program that runs keeps its code.
        .filter(|body| !programs.iter().any(|p| p.run_by.is_some() && p.body == *body)),
    );
  }
  for python in &programs {
    let literal_text = |group: &[Range<usize>]| -> String {
      group.iter().flat_map(|part| &characters[python.body.clone()][part.clone()]).collect()
    };
    let literals = &python.program.literals;
    if !runs_nothing && literals.iter().any(|group| is_loop_part(&unescaped(&literal_text(group))))
    {
      continue;
    }
    for group in literals {
      if runs_nothing || no_wait(&unescaped(&literal_text(group))) {
        removed.extend(
          group.iter().map(|part| python.body.start + part.start..python.body.start + part.end),
        );
      }
    }
  }
  if removed.is_empty() {
    return Cow::Borrowed(command);
  }
  Cow::Owned(
    characters
      .iter()
      .enumerate()
      .filter(|(at, _)| !removed.iter().any(|range| range.contains(at)))
      .map(|(_, character)| *character)
      .collect(),
  )
}

/// The Python programs of the heredocs that only handle text.
fn python_bodies(command: &str, characters: &[char], commands: &[Command]) -> Vec<PythonBody> {
  let mut bodies = Vec::new();
  for (at, one) in commands.iter().enumerate() {
    let Some(body) = one.heredoc_body.clone().filter(|_| !one.heredoc_expansions) else {
      continue;
    };
    let run_by = if reads_program_from_stdin(one) {
      Some(at)
    } else if let Some(file) = written_python_file(one) {
      commands.get(at + 1).filter(|next| runs_file(next, file)).map(|_| at + 1)
    } else {
      continue;
    };
    let Some(program) = text_only_program(&characters[body.clone()]) else {
      continue;
    };
    // An import can load another file indirectly, including a package initializer, which a shell redirect or another
    // program's string can write.
    if !program.modules.is_empty()
      && (command.contains("__init__.py")
        || commands.iter().any(|other| {
          other.heredoc_body.as_ref() != Some(&body)
            && (other.redirects.iter().any(|output| output.target.ends_with(".py"))
              || name(other) == Some("tee") && other.words.iter().any(|word| word.ends_with(".py")))
        }))
    {
      continue;
    }
    if program.modules.iter().any(|module| {
      let top = module.split('.').next().unwrap_or(module);
      command.match_indices(&format!("{top}.py")).any(|(at, _)| {
        !command[..at].ends_with(|before: char| before == '_' || before.is_alphanumeric())
      })
    }) {
      continue;
    }
    bodies.push(PythonBody { program, body, run_by });
  }
  bodies
}

/// The words after a bare `python` command and its flags that change nothing here.
fn python_arguments(command: &Command) -> Option<&[String]> {
  let start = command_start(&command.words)?;
  if !PYTHONS.contains(&command.words[start].as_str())
    || command.words[..start].iter().any(|word| is_assignment(word))
  {
    return None;
  }
  let arguments = &command.words[start + 1..];
  let flags =
    arguments.iter().take_while(|word| ["-B", "-E", "-I", "-s", "-u"].contains(&word.as_str()));
  Some(&arguments[flags.count()..])
}

fn reads_program_from_stdin(command: &Command) -> bool {
  python_arguments(command)
    .is_some_and(|arguments| arguments.first().is_none_or(|first| first == "-"))
    && !command.redirects.iter().any(|redirect| redirect.operator.contains('<'))
}

/// The `.py` file that a `cat` replaces with its heredoc body.
fn written_python_file(command: &Command) -> Option<&str> {
  let mut outputs = command.redirects.iter().filter(|redirect| redirect.operator.contains('>'));
  let (Some(output), None) = (outputs.next(), outputs.next()) else {
    return None;
  };
  (name(command) == Some("cat")
    && command_start(&command.words).is_some_and(|start| command.words.len() == start + 1)
    && matches!(output.operator.as_str(), ">" | ">|")
    && output.target.ends_with(".py"))
  .then_some(output.target.as_str())
}

fn runs_file(command: &Command, file: &str) -> bool {
  python_arguments(command)
    .is_some_and(|arguments| arguments.first().is_some_and(|first| first == file))
}

/// The text a literal stands for, near enough for the wait rules: its escaped newlines and tabs as space.
fn unescaped(literal: &str) -> String {
  let mut text = String::new();
  let mut rest = literal.chars();
  while let Some(character) = rest.next() {
    if character != '\\' {
      text.push(character);
      continue;
    }
    match rest.next() {
      Some('n') => text.push('\n'),
      Some('t' | 'r') => text.push(' '),
      Some('\n') | None => {}
      Some(other) => text.push(other),
    }
  }
  text
}

/// Whether a text holds part of a loop, so that other text completes it: a shell `do` without its `done` or the
/// reverse, both without their loop word, or a line that is a Python loop header.
fn is_loop_part(text: &str) -> bool {
  static PATTERNS: OnceLock<[Regex; 4]> = OnceLock::new();
  let patterns = PATTERNS.get_or_init(|| {
    [
      r"(?m);[ \t]*do\b|^[ \t]*do\b|\bdo[ \t]*$",
      r"(?m);[ \t]*done\b|^[ \t]*done\b",
      r"\b(for|while|until)\b",
      r"\bwhile\b|\bfor\b.*\bin\b.*:",
    ]
    .map(|pattern| Regex::new(pattern).expect("loop part pattern is valid"))
  });
  let [opens, closes, word, python_header] =
    patterns.each_ref().map(|pattern| pattern.is_match(text).unwrap_or(true));
  opens != closes || (opens && !word) || python_header
}

/// Whether a simple command runs no file and no text it is given.
fn cannot_run(command: &Command) -> bool {
  reads_with_git(command) || is_one_of(command, |words| NON_RUNNERS.contains(&words[0].as_str()))
}

fn reads_with_git(command: &Command) -> bool {
  is_one_of(command, |words| starts_with_one_of(words, GIT_READERS))
}

/// Whether a simple command runs no note file it names or is given.
fn cannot_run_a_note(command: &Command) -> bool {
  cannot_run(command)
    || is_one_of(command, |words| {
      NOTE_TOOLS.contains(&words[0].as_str())
        || starts_with_one_of(words, TEXT_TAKERS)
        // A `for` over `PATH` changes what a later name runs.
        || (words[0] == "for" && words.get(1).is_some_and(|variable| variable != "PATH"))
    })
}

/// Whether `allowed` accepts the words from the command word on. An assignment in front of a command, or one to
/// `PATH`, can change what a name runs.
fn is_one_of(command: &Command, allowed: impl Fn(&[String]) -> bool) -> bool {
  let words = &command.words;
  // A substitution that the lexer keeps as text was quoted, and `test -v` still runs one in a subscript.
  if words.iter().any(|word| word.contains("$(") || word.contains('`')) {
    return false;
  }
  match command_start(words) {
    Some(start) => {
      allowed(&words[start..]) && !words[..start].iter().any(|word| is_assignment(word))
    }
    None => !words.iter().any(|word| word.starts_with("PATH=")),
  }
}

fn starts_with_one_of(words: &[String], prefixes: &[&[&str]]) -> bool {
  prefixes.iter().any(|prefix| {
    words.len() >= prefix.len() && words.iter().zip(*prefix).all(|(word, part)| word == part)
  })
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

/// Whether every file that a `cat` or `tee` writes is a note.
fn writes_only_notes(command: &Command) -> bool {
  let redirected = command
    .redirects
    .iter()
    .filter(|redirect| redirect.operator.contains('>') && !redirect.target.starts_with('&'))
    .map(|redirect| redirect.target.as_str());
  let named = command
    .words
    .iter()
    .skip(command_start(&command.words).map_or(0, |start| start + 1))
    .filter(|word| name(command) == Some("tee") && !word.starts_with('-'))
    .map(String::as_str);
  redirected
    .chain(named)
    .all(|file| file == "/dev/null" || file.ends_with(".md") || file.ends_with(".txt"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_written_package_can_run_on_import() {
    let command = concat!(
      "mkdir json; cat > json/__init__.py <<'E'\nimport time\ntime.sleep(600)\nE\n",
      "python3 - <<'E'\nimport json\nE",
    );
    assert!(without_written_bodies(command, |_| true).contains("time.sleep(600)"));
    let indirect = concat!(
      "cat > fractions.py <<'E'\nimport time\ntime.sleep(600)\nE\n",
      "python3 - <<'E'\nimport statistics\nE",
    );
    assert!(without_written_bodies(indirect, |_| true).contains("time.sleep(600)"));
    let from_python = concat!(
      "mkdir json; python3 - <<'E'\nopen('json/__init__.py', 'w').write('time.sleep(600)')\nE\n",
      "python3 - <<'E'\nimport json\nE",
    );
    assert!(without_written_bodies(from_python, |_| false).contains("time.sleep(600)"));
    let note = "cat > a.txt <<'E'\nsleep 600\nE\npython3 - <<'E'\nimport json\nE";
    assert!(!without_written_bodies(note, |_| true).contains("sleep 600"));
  }
}
