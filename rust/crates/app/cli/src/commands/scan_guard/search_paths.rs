//! The search commands that name no path. A recursive `grep`, an `rg` or an `fd` with no path searches the directory it
//! runs in, and so does a `find` with no starting point. This module gives each such search the path `.` where the
//! command takes its path, so the resolver reads it as the directory after the latest `cd`, or the hook's cwd, and the
//! search rules judge the command as they judge the same command with `.`. A search inside a double-quoted command
//! substitution or backtick pair gets the same path, judged as the command it runs.
//!
//! A `grep` without a recursive flag reads its operands. An `rg` that a pipe or an input redirection feeds reads
//! standard input. A search whose options only print help, a version or the rg type list runs no search. None of these
//! gets a path.

use std::sync::OnceLock;

use regex::Regex;

use super::substitution::quoted_substitutions;
use super::words::{WRAPPERS, is_option_or_count, strip_quotes};
use crate::commands::shell_lexer::{self, is_assignment};

/// The words that open a command without naming it.
const KEYWORDS: &[&str] = &["if", "then", "else", "elif", "do", "while", "until", "!", "{"];

/// A command segment: the text between separators that are not quoted. `>&` and `&>` are redirections, so their `&` is
/// part of the segment.
const SEGMENT: &str = r#"(?s)(?:"(?:[^"\\]|\\.)*"|'[^']*'|\\.|[<>]&|&>|[<>]|[^|;&\n()`"'\\<>])+"#;

/// A token of a command segment: a redirection operator, or a word with its quoted spans and escapes. A word ends at a
/// redirection character, so `path>out` is a word and an operator.
const TOKEN: &str =
  r#"(?s)(?P<op>\d*&?[<>]+&?)|(?P<word>(?:"(?:[^"\\]|\\.)*"|'[^']*'|\\.|[^\s"'\\<>])+)"#;

/// A quoted span or an escape, which the input-redirection check reads as text.
const QUOTED: &str = r#"(?s)"(?:[^"\\]|\\.)*"|'[^']*'|\\."#;

/// An input redirection and its target.
const INPUT: &str = r"(?:^|[^<])\d*<(?:<<?)?\s*(\S*)";

/// The options of one search command. A value option takes the next word, or the rest of its cluster. A pattern option
/// gives the pattern, so each operand is a path. A stop option ends the options: the words from it on are the command
/// that `fd` runs. An info option runs no search. A directories option whose value is `recurse` makes a grep recursive.
struct Flags {
  value_short: &'static str,
  pattern_short: &'static str,
  recursive_short: &'static str,
  stop_short: &'static str,
  info_short: &'static str,
  directories_short: &'static str,
  value_long: &'static [&'static str],
  pattern_long: &'static [&'static str],
  recursive_long: &'static [&'static str],
  path_long: &'static [&'static str],
  stop_long: &'static [&'static str],
  info_long: &'static [&'static str],
  directories_long: &'static [&'static str],
}

const GREP: Flags = Flags {
  value_short: "ABCDdefm",
  pattern_short: "ef",
  recursive_short: "rR",
  stop_short: "",
  info_short: "V",
  directories_short: "d",
  value_long: &[
    "--regexp",
    "--file",
    "--max-count",
    "--after-context",
    "--before-context",
    "--context",
    "--directories",
    "--devices",
    "--include",
    "--exclude",
    "--exclude-from",
    "--exclude-dir",
    "--label",
    "--binary-files",
    "--group-separator",
  ],
  pattern_long: &["--regexp", "--file"],
  recursive_long: &["--recursive", "--dereference-recursive"],
  path_long: &[],
  stop_long: &[],
  info_long: &["--help", "--version"],
  directories_long: &["--directories"],
};

const RG: Flags = Flags {
  value_short: "ABCdEefgjmMrtT",
  pattern_short: "ef",
  recursive_short: "",
  stop_short: "",
  info_short: "hV",
  directories_short: "",
  value_long: &[
    "--regexp",
    "--file",
    "--glob",
    "--iglob",
    "--type",
    "--type-not",
    "--type-add",
    "--type-clear",
    "--max-count",
    "--after-context",
    "--before-context",
    "--context",
    "--max-depth",
    "--max-columns",
    "--threads",
    "--encoding",
    "--engine",
    "--replace",
    "--sort",
    "--sortr",
    "--color",
    "--colors",
    "--context-separator",
    "--field-match-separator",
    "--path-separator",
    "--pre",
    "--pre-glob",
    "--max-filesize",
    "--ignore-file",
    "--dfa-size-limit",
    "--regex-size-limit",
    "--hyperlink-format",
    "--hostname-bin",
    "--generate",
  ],
  pattern_long: &["--regexp", "--file", "--files"],
  recursive_long: &[],
  path_long: &[],
  stop_long: &[],
  info_long: &["--help", "--version", "--type-list"],
  directories_long: &[],
};

const FD: Flags = Flags {
  value_short: "cdEejoSt",
  pattern_short: "",
  recursive_short: "",
  stop_short: "xX",
  info_short: "hV",
  directories_short: "",
  value_long: &[
    "--max-depth",
    "--min-depth",
    "--exact-depth",
    "--type",
    "--extension",
    "--exclude",
    "--size",
    "--owner",
    "--color",
    "--threads",
    "--changed-within",
    "--changed-before",
    "--max-results",
    "--format",
    "--ignore-file",
    "--path-separator",
    "--max-buffer-time",
    "--search-path",
    "--base-directory",
  ],
  pattern_long: &[],
  recursive_long: &[],
  path_long: &["--search-path", "--base-directory"],
  stop_long: &["--exec", "--exec-batch"],
  info_long: &["--help", "--version"],
  directories_long: &[],
};

/// A shell word of a command segment, with its span in the segment. A redirection operator and its target are not words.
struct Word<'a> {
  start: usize,
  end: usize,
  text: &'a str,
}

/// The options and operands of one search command.
#[derive(Default)]
struct Scanned {
  /// The words that are not options, before any stop option.
  operands: Vec<String>,
  /// The index in the command's arguments of the first operand.
  first_operand: Option<usize>,
  /// Separate arguments consumed as explicit regular expressions.
  patterns: Vec<usize>,
  /// Each option that takes a value, with that value.
  values: Vec<(String, String)>,
  pattern_given: bool,
  recursive: bool,
  path_given: bool,
  info: bool,
  /// The index in the command's arguments of the stop option that begins the command `fd` runs.
  stop: Option<usize>,
}

impl Scanned {
  /// Whether the search runs a search and takes no path from its operands, so it searches the directory it runs in.
  fn needs_default_path(&self) -> bool {
    let pattern = usize::from(!self.pattern_given);
    !self.info && !self.path_given && self.operands.len() <= pattern
  }
}

/// What one `grep`, `rg` or `fd` call searches.
pub(super) struct Search {
  /// The paths it names; empty when it searches the directory it runs in.
  pub(super) paths: Vec<String>,
  /// The options that take a value, with that value.
  pub(super) values: Vec<(String, String)>,
}

/// The search of `name` with the arguments `args`, which are unquoted words. `None` when the call walks no directory:
/// an unknown command, a `grep` without a recursive flag, or a call that only prints help.
pub(super) fn search_of(name: &str, args: &[String]) -> Option<Search> {
  let (flags, recursive_only) = match name {
    "grep" | "egrep" | "fgrep" => (&GREP, true),
    "rg" => (&RG, false),
    "fd" => (&FD, false),
    _ => return None,
  };
  let words: Vec<Word<'_>> =
    args.iter().map(|text| Word { start: 0, end: 0, text: text.as_str() }).collect();
  let scanned = scan_options(&words, flags);
  if scanned.info || (recursive_only && !scanned.recursive) {
    return None;
  }
  let mut paths = scanned.operands;
  if !scanned.pattern_given && !paths.is_empty() {
    paths.remove(0);
  }
  let named =
    scanned.values.iter().filter(|(option, _)| flags.path_long.contains(&option.as_str()));
  paths.extend(named.map(|(_, path)| path.clone()));
  Some(Search { paths, values: scanned.values })
}

/// The shell text with the path `.` given to each search that names none, including a search inside a substitution. The
/// `.` goes where the command takes its path: a `find` gets it after its global options, and an `fd` gets it before its
/// stop option.
pub(super) fn with_cwd_paths(shell: &str) -> String {
  with_segment_paths(&with_substitution_paths(shell))
}

/// The shell text with the path `.` given to each search segment that names none.
fn with_segment_paths(shell: &str) -> String {
  let mut out = String::with_capacity(shell.len() + 2);
  let mut copied = 0;
  for segment in segment_pattern().find_iter(shell) {
    if let Some((at, insert)) = default_path(segment.as_str(), &shell[..segment.start()]) {
      let at = segment.start() + at;
      out.push_str(&shell[copied..at]);
      out.push_str(insert);
      copied = at;
    }
  }
  out.push_str(&shell[copied..]);
  out
}

/// The shell text with `with_cwd_paths` applied to the command text of each substitution that a double-quoted string
/// holds. The text is read as its own command, so a search in it gets the same path as the search at top level.
fn with_substitution_paths(shell: &str) -> String {
  let mut out = String::with_capacity(shell.len() + 2);
  let mut copied = 0;
  for (start, end) in quoted_substitutions(shell) {
    out.push_str(&shell[copied..start]);
    out.push_str(&with_cwd_paths(&shell[start..end]));
    copied = end;
  }
  out.push_str(&shell[copied..]);
  out
}

/// The shell text with `_` in place of each pattern of a `grep` or `rg`, and each separator of `awk -F`, that holds a
/// lone `/`: such a `/` is no search root, and a later rewrite that drops quote characters would show it as one.
pub(super) fn mask_root_patterns(shell: &str) -> String {
  // A text the lexer cannot read keeps every `/`.
  if !shell.contains('/') || shell_lexer::commands(shell).is_err() {
    return shell.to_string();
  }
  let mut spans = Vec::new();
  root_pattern_spans(shell, 0, &mut spans);
  spans.sort_unstable();
  let mut out = String::with_capacity(shell.len());
  let mut copied = 0;
  for (start, end) in spans {
    out.push_str(&shell[copied..start]);
    out.push('_');
    copied = end;
  }
  out.push_str(&shell[copied..]);
  out
}

/// The span of each such `/` in `shell`, which starts at byte `base` of the whole text.
fn root_pattern_spans(shell: &str, base: usize, spans: &mut Vec<(usize, usize)>) {
  for (start, end) in quoted_substitutions(shell) {
    root_pattern_spans(&shell[start..end], base + start, spans);
  }
  for segment in segment_pattern().find_iter(shell) {
    let words = operands(segment.as_str());
    let Some(index) = words.iter().position(|word| !is_prefix_word(word.text)) else { continue };
    let args = &words[index + 1..];
    let patterns: Vec<usize> = match command_name(words[index].text).as_str() {
      "grep" | "egrep" | "fgrep" => pattern_words(args, &GREP),
      "rg" => pattern_words(args, &RG),
      "awk" => (1..args.len()).filter(|at| strip_quotes(args[at - 1].text) == "-F").collect(),
      _ => continue,
    };
    for word in patterns.into_iter().map(|at| &args[at]) {
      if holds_lone_slash(word.text) {
        let offset = base + segment.start();
        spans.push((offset + word.start, offset + word.end));
      }
    }
  }
}

/// Whether a word is a `/`, or a quoted text with a `/` standing alone in it. Any quote characters around the `/` are
/// ignored. A word that runs a substitution inside double quotes does not count.
fn holds_lone_slash(word: &str) -> bool {
  let runs = !word.starts_with('\'') && (word.contains("$(") || word.contains('`'));
  !runs && word.split_whitespace().any(|part| strip_quotes(part) == "/")
}

/// The indexes of the arguments that give a search its patterns: the value of `-e` or `--regexp`, else the first
/// operand.
fn pattern_words(args: &[Word<'_>], flags: &Flags) -> Vec<usize> {
  let scanned = scan_options(args, flags);
  // GNU grep accepts abbreviated long options that the scanner cannot resolve.
  if args.iter().any(|arg| {
    let word = strip_quotes(arg.text);
    let name = word.split('=').next().unwrap_or_default();
    name.starts_with("--")
      && name.len() > 2
      && flags.pattern_long.iter().any(|option| *option != name && option.starts_with(name))
  }) {
    return Vec::new();
  }
  if scanned.pattern_given { scanned.patterns } else { scanned.first_operand.into_iter().collect() }
}

/// Whether a find word begins its expression, so it is not a starting point.
pub(super) fn is_find_expression_start(word: &str) -> bool {
  word.starts_with(['-', '(', '!']) || word.starts_with("\\(") || word.starts_with("\\!")
}

/// The index of a find command's first word after its global options: `-H`, `-L`, `-P`, `-O<level>`, and `-D <flags>`.
pub(super) fn find_operands_start(words: &[&str]) -> usize {
  let mut index = 0;
  while let Some(word) = words.get(index) {
    index += match *word {
      "-H" | "-L" | "-P" => 1,
      "-D" => 2,
      _ if word
        .strip_prefix("-O")
        .is_some_and(|level| level.chars().all(|c| c.is_ascii_digit())) =>
      {
        1
      }
      _ => break,
    };
  }
  index.min(words.len())
}

/// The offset in a command segment where its default path goes, and the text that gives it. `before` is the shell text
/// ahead of this segment, which ends with a pipe when standard input feeds the segment.
fn default_path(segment: &str, before: &str) -> Option<(usize, &'static str)> {
  let words = operands(segment);
  let index = words.iter().position(|word| !is_prefix_word(word.text))?;
  match command_name(words[index].text).as_str() {
    "find" => find_default_path(&words, index),
    name => search_default_path(name, &words[index + 1..], before, segment),
  }
}

/// A find with no starting point gets its path after its global options.
fn find_default_path(words: &[Word<'_>], index: usize) -> Option<(usize, &'static str)> {
  let args = &words[index + 1..];
  let texts: Vec<&str> = args.iter().map(|word| word.text).collect();
  let start = find_operands_start(&texts);
  if texts.get(start).is_some_and(|word| !is_find_expression_start(word)) {
    return None;
  }
  let at = if start == 0 { words[index].end } else { args[start - 1].end };
  Some((at, " ."))
}

/// A grep, rg or fd with no path gets the path `.`. A grep counts only with a recursive flag. An rg counts unless
/// standard input feeds it.
fn search_default_path(
  name: &str,
  args: &[Word<'_>],
  before: &str,
  segment: &str,
) -> Option<(usize, &'static str)> {
  let (flags, recursive_only) = match name {
    "grep" => (&GREP, true),
    "rg" if !reads_stdin(before, segment) => (&RG, false),
    "fd" => (&FD, false),
    _ => return None,
  };
  let scanned = scan_options(args, flags);
  if !scanned.needs_default_path() || (recursive_only && !scanned.recursive) {
    return None;
  }
  Some(match scanned.stop {
    Some(stop) => (args[stop].start, ". "),
    None => (segment.trim_end().len(), " ."),
  })
}

/// The words of a segment. A redirection operator is not a word, and the word after it is its target.
fn operands(segment: &str) -> Vec<Word<'_>> {
  let mut words = Vec::new();
  let mut target_next = false;
  for captures in token_pattern().captures_iter(segment) {
    let whole = captures.get(0).expect("a match has a whole span");
    if captures.name("op").is_some() {
      target_next = true;
    } else if std::mem::take(&mut target_next) {
      continue;
    } else {
      words.push(Word { start: whole.start(), end: whole.end(), text: whole.as_str() });
    }
  }
  words
}

/// Whether a word precedes a command's name: a keyword, a wrapper, an assignment, or an option or count of a wrapper.
fn is_prefix_word(text: &str) -> bool {
  let bare = strip_quotes(text);
  KEYWORDS.contains(&bare.as_str())
    || WRAPPERS.contains(&bare.as_str())
    || is_assignment(&bare)
    || is_option_or_count(&bare)
}

/// The file name of a command word, so `/usr/bin/grep` is `grep`.
fn command_name(text: &str) -> String {
  strip_quotes(text).rsplit('/').next().unwrap_or_default().to_string()
}

/// Whether an rg segment reads standard input: a pipe feeds it, or an input redirection other than the null device.
/// The pipe may come before an opening parenthesis, as in `cat x | (rg foo)`, so the parentheses are skipped.
fn reads_stdin(before: &str, segment: &str) -> bool {
  let piped = before.trim_end_matches(|c: char| c.is_whitespace() || c == '(');
  if piped.ends_with("|&") || (piped.ends_with('|') && !piped.ends_with("||")) {
    return true;
  }
  let unquoted = quoted_pattern().replace_all(segment, "\"\"");
  input_pattern()
    .captures_iter(&unquoted)
    .any(|captures| captures.get(1).is_some_and(|target| target.as_str() != "/dev/null"))
}

/// Reads a search command's arguments under its flags. Scanning ends at a stop option.
fn scan_options(args: &[Word<'_>], flags: &Flags) -> Scanned {
  let mut scanned = Scanned::default();
  let mut options_end = false;
  let mut index = 0;
  while index < args.len() {
    let at = index;
    let word = strip_quotes(args[index].text);
    index += 1;
    if options_end || !word.starts_with('-') || word == "-" {
      scanned.first_operand.get_or_insert(at);
      scanned.operands.push(word);
    } else if word == "--" {
      options_end = true;
    } else if word.starts_with("--") {
      let (name, inline) = match word.split_once('=') {
        Some((name, value)) => (name, Some(value.to_string())),
        None => (word.as_str(), None),
      };
      if flags.stop_long.contains(&name) {
        scanned.stop = Some(at);
        break;
      }
      scanned.pattern_given |= flags.pattern_long.contains(&name);
      scanned.recursive |= flags.recursive_long.contains(&name);
      scanned.path_given |= flags.path_long.contains(&name);
      scanned.info |= flags.info_long.contains(&name);
      let mut value = inline;
      if value.is_none() && flags.value_long.contains(&name) {
        if name == "--regexp" && index < args.len() {
          scanned.patterns.push(index);
        }
        value = args.get(index).map(|next| strip_quotes(next.text));
        index += 1;
      }
      scanned.recursive |=
        flags.directories_long.contains(&name) && value.as_deref() == Some("recurse");
      if let Some(value) = value {
        scanned.values.push((name.to_string(), value));
      }
    } else {
      let letters: Vec<char> = word.chars().skip(1).collect();
      for (position, letter) in letters.iter().enumerate() {
        if flags.stop_short.contains(*letter) {
          scanned.stop = Some(at);
          return scanned;
        }
        scanned.recursive |= flags.recursive_short.contains(*letter);
        scanned.pattern_given |= flags.pattern_short.contains(*letter);
        scanned.info |= flags.info_short.contains(*letter);
        if flags.value_short.contains(*letter) {
          let attached: String = letters[position + 1..].iter().collect();
          let value = if attached.is_empty() {
            if *letter == 'e' && index < args.len() {
              scanned.patterns.push(index);
            }
            let next = args.get(index).map(|next| strip_quotes(next.text));
            index += 1;
            next
          } else {
            Some(attached)
          };
          scanned.recursive |=
            flags.directories_short.contains(*letter) && value.as_deref() == Some("recurse");
          if let Some(value) = value {
            scanned.values.push((format!("-{letter}"), value));
          }
          break;
        }
      }
    }
  }
  scanned
}

fn segment_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| Regex::new(SEGMENT).expect("segment pattern is valid"))
}

fn token_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| Regex::new(TOKEN).expect("token pattern is valid"))
}

fn quoted_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| Regex::new(QUOTED).expect("quoted pattern is valid"))
}

fn input_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| Regex::new(INPUT).expect("input pattern is valid"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_dot_goes_where_a_search_without_a_path_takes_it() {
    assert_eq!(with_cwd_paths("grep -rl X --include=*.json"), "grep -rl X --include=*.json .");
    assert_eq!(with_cwd_paths("grep -rl X 2>/dev/null | head"), "grep -rl X 2>/dev/null . | head");
    assert_eq!(with_cwd_paths("grep -rl X 2>&1 | head"), "grep -rl X 2>&1 . | head");
    assert_eq!(with_cwd_paths("cd /a && rg -l X"), "cd /a && rg -l X .");
    assert_eq!(with_cwd_paths("echo $(rg -l X)"), "echo $(rg -l X .)");
    assert_eq!(with_cwd_paths("rg foo < /dev/null"), "rg foo < /dev/null .");
    assert_eq!(with_cwd_paths("cat x || rg foo"), "cat x || rg foo .");
    assert_eq!(with_cwd_paths("grep -A 3 -r X"), "grep -A 3 -r X .");
    assert_eq!(with_cwd_paths("grep -e X -r"), "grep -e X -r .");
    assert_eq!(with_cwd_paths("find -name X"), "find . -name X");
    assert_eq!(with_cwd_paths("find -L -name X"), "find -L . -name X");
    assert_eq!(with_cwd_paths("fd -e json -x cat"), "fd -e json . -x cat");
    assert_eq!(with_cwd_paths("fd foo -x cat ~/.charliebot"), "fd foo . -x cat ~/.charliebot");
    assert_eq!(with_cwd_paths("fd foo"), "fd foo .");
    assert_eq!(
      with_cwd_paths(r#"echo "$(grep -r foo 2>/dev/null)""#),
      r#"echo "$(grep -r foo 2>/dev/null .)""#
    );
    assert_eq!(with_cwd_paths(r#"echo "`grep -rl foo`""#), r#"echo "`grep -rl foo .`""#);
    assert_eq!(with_cwd_paths(r#"x="$(grep -rl foo)""#), r#"x="$(grep -rl foo .)""#);
    assert_eq!(with_cwd_paths(r#"echo "$(grep -rl "foo")""#), r#"echo "$(grep -rl "foo" .)""#);
  }

  #[test]
  fn a_search_with_a_path_or_no_recursive_flag_or_stdin_is_unchanged() {
    for command in [
      "grep -rl X .",
      "grep -rl X ~/.charliebot",
      "grep -e X -r ~/.charliebot",
      "grep -l X",
      "grep X",
      "cat x | grep foo",
      "cat x | rg foo",
      "cat x | rg foo | head",
      "rg -l X -",
      "rg foo < file.txt",
      "rg foo <<EOF\nbody\nEOF",
      "find . -name X",
      "find -L ~/.charliebot -name X",
      "fd foo ~/.charliebot",
      "rg --help",
      "rg --type-list",
      "grep --version",
      "echo grep -r X",
      r#"echo "$(grep -rl foo .)""#,
      r#"echo "$(grep -l foo metadata.json)""#,
      r#"echo "$(cat x | rg foo)""#,
    ] {
      assert_eq!(with_cwd_paths(command), command, "{command}");
    }
  }
}
