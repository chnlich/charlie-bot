//! The text the rooted search rule reads, in which a root path stands only where it can be a word of a command. A
//! slash inside a longer quoted word is text, a root quoted as one word counts as its bare form, and each script that
//! `ssh`, `eval` or a shell's `-c` runs is a line of its own. A command that the shell lexer cannot read keeps its text.

use std::collections::HashSet;
use std::sync::OnceLock;

use charliebot_core::running_release::BINARY_NAME;
use charliebot_core::ssh::SSH_PROGRAM;
use regex::{Captures, Regex};

use super::command::{base_name, nested_text, ssh_call, unwrap};
use super::search_paths::mask_root_patterns;
use super::shell::shell_text;
use crate::commands::shell_lexer::{self, Command};

/// The commands whose own arguments are patterns and paths, never scripts.
const SEARCH_PROGRAMS: &[&str] = &["ag", "egrep", "fd", "fgrep", "find", "grep", "rg"];

/// The arguments of `find` and `fd` after which the words are a command that runs.
const EXEC_ARGS: &[&str] = &["-exec", "-execdir", "-ok", "-okdir", "-x", "-X", "--exec"];

/// The commands that run no file and no text they are given, so what a command text writes beside them stays unrun.
/// A command outside this list may run it.
const TEXT_KEEPERS: &[&str] = &[
  "echo", "printf", "cat", "tee", "cd", "pwd", "ls", "head", "tail", "wc", "grep", "rg", "date",
  "mkdir", "sleep", "true", "false", "test", "[", "[[", "for", "if", "while", "read", "fi", "done",
  "df",
];

/// Stands for a longer word that is text.
const TEXT_WORD: &str = "_";

/// `search`, the rule's shell text of `command`, as the rooted search rule reads it. `rooted` is that rule's pattern.
pub(super) fn text(search: &str, command: &str, rooted: &Regex) -> String {
  let Ok(commands) = shell_lexer::commands(command) else {
    return search.to_string();
  };
  let mut text = words(search, rooted);
  for script in commands.iter().filter_map(script) {
    let script = mask_root_patterns(&script);
    text.push('\n');
    text.push_str(&self::text(&shell_text(&script), &script, rooted));
  }
  text
}

/// The script that `ssh`, `eval` or a shell's `-c` runs.
fn script(command: &Command) -> Option<String> {
  let argv = unwrap(&command.words).ok()?.argv;
  if base_name(argv.first()?) != SSH_PROGRAM {
    return nested_text(&argv);
  }
  let (_, remote) = ssh_call(&argv[1..]).ok()??;
  (!remote.is_empty()).then(|| remote.join(" "))
}

/// The words that a search command of `shell` takes as patterns or paths.
fn search_arguments(shell: &str) -> HashSet<String> {
  let mut arguments = HashSet::new();
  for command in shell_lexer::commands(shell).unwrap_or_default() {
    let Ok(invocation) = unwrap(&command.words) else { continue };
    if invocation.argv.first().is_some_and(|name| SEARCH_PROGRAMS.contains(&base_name(name))) {
      let own = invocation.argv[1..].iter().take_while(|word| !EXEC_ARGS.contains(&word.as_str()));
      arguments.extend(own.cloned());
    }
  }
  arguments
}

/// The words that `echo` and `printf` write as text: none unless every command of the text leaves what they write unrun.
fn written_text(shell: &str) -> HashSet<String> {
  let commands = shell_lexer::commands(shell).unwrap_or_default();
  // The command behind any wrappers. `$` stands for one that cannot be read, so the text counts as run.
  let name = |command: &Command| match unwrap(&command.words) {
    Ok(invocation) => invocation.argv.first().cloned().unwrap_or_default(),
    Err(_) => "$".to_string(),
  };
  // `charliebot` runs commands under other subcommands, so only the listing of a session's tree keeps the text.
  let keeps_text = |command: &Command| {
    let name = name(command);
    name.is_empty()
      || TEXT_KEEPERS.contains(&name.as_str())
      || command.words.starts_with(&[BINARY_NAME, "session", "tree"].map(String::from))
  };
  if !commands.iter().all(keeps_text) {
    return HashSet::new();
  }
  let mut written = HashSet::new();
  for (index, command) in commands.iter().enumerate() {
    let piped_on = commands.get(index + 1).is_some_and(|next| next.piped);
    if command.scope.is_empty() && !piped_on && matches!(name(command).as_str(), "echo" | "printf")
    {
      written.extend(command.words.iter().cloned());
    }
  }
  written
}

/// `shell` with each quoted span read as the word it is. A span that holds whitespace is text, unless a command other
/// than a search takes it and it reads as a rooted search, as a script for it would. A quoted root that is a whole word loses its quotes.
fn words(shell: &str, rooted: &Regex) -> String {
  if !shell.contains(['"', '\'']) {
    return shell.to_string();
  }
  let arguments = search_arguments(shell);
  let written = written_text(shell);
  quoted_pattern()
    .replace_all(shell, |captures: &Captures<'_>| {
      let span = captures.get(0).expect("group 0 is the whole match");
      let whole = span.as_str();
      if whole.starts_with('\\') {
        return whole.to_string();
      }
      let mut inner = whole[1..whole.len() - 1].to_string();
      if whole.starts_with('"') {
        inner = escape_pattern().replace_all(&inner, "$1").into_owned();
      }
      if inner.contains(char::is_whitespace) {
        // Double quotes run an unescaped substitution, so its words are commands.
        let substitutes = whole.starts_with('"') && {
          let kept = escape_pattern().replace_all(whole, "");
          kept.contains('`') || kept.contains("$(")
        };
        let script = !arguments.contains(&inner)
          && (substitutes || !written.contains(&inner))
          && rooted.is_match(&words(&mask_root_patterns(&inner), rooted));
        return if script { whole.to_string() } else { TEXT_WORD.to_string() };
      }
      let ends_word = |next: Option<char>| {
        next.is_none_or(|character| character.is_whitespace() || ";&|()".contains(character))
      };
      let whole_word = ends_word(shell[..span.start()].chars().next_back())
        && ends_word(shell[span.end()..].chars().next());
      // A quoted `~` names a directory called `~`, not the home directory.
      if whole_word && !inner.starts_with('~') && rooted.is_match(&format!("find {inner}")) {
        inner
      } else {
        whole.to_string()
      }
    })
    .into_owned()
}

/// A quoted span, or an escaped character, which opens no span.
fn quoted_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r#"(?s)"(?:[^"\\]|\\.)*"|'[^']*'|\\."#).expect("quoted pattern is valid")
  })
}

/// An escape that double quotes remove.
fn escape_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| Regex::new(r#"\\([$`"\\])"#).expect("escape pattern is valid"))
}

#[cfg(test)]
mod tests;
