//! The shell structure of a Bash call, as the read-budget hook judges it. The call's commands are split at its list and
//! pipe operators. Each command keeps its words without the stream redirects, and records whether the call shows its
//! output to the model. `material_commands` then drops each command that brings no material: a `cd`, a command whose
//! output is discarded to `/dev/null` or a file, and a filter that reads only its stdin and narrows an exempt read's
//! output. The commands that remain are the call's material, which `read_budget.rs` classifies: exempt, or subject to
//! the per-output limit.
//!
//! This module reads shell text only. The caller passes the test for an exempt read, so the CharlieBot verb tables stay
//! in `read_budget.rs`.

use std::ops::RangeInclusive;
use std::sync::OnceLock;

use regex::Regex;

/// One command of a Bash call, with its stream redirects removed.
pub(super) struct Command {
  /// The command's words, quotes removed, without its redirect operators and their targets.
  pub(super) words: Vec<String>,
  /// Whether the tool shows the command's output to the model: its stdout, or the stderr it sends to the stdout.
  /// A stderr that keeps its own stream is not measured here: a read's stderr is empty or a short error.
  shown: bool,
  /// Whether every redirect of the command is one this module models. A command with an input redirect or a heredoc,
  /// or a duplicate of a stream it does not model, passes as written.
  pub(super) modelled: bool,
  piped_in: bool,
  piped_out: bool,
}

/// A word with its quotes removed. `plain` is false when any part of the word was quoted or escaped, so the word cannot
/// be a redirect operator.
struct Word {
  text: String,
  plain: bool,
}

/// The words of one command, whether a pipe joins it to the command before it, and whether a heredoc belongs to it.
struct Segment {
  words: Vec<Word>,
  piped_in: bool,
  heredoc: bool,
}

/// The state of the segment splitter.
#[derive(Default)]
struct Splitter {
  segments: Vec<Segment>,
  words: Vec<Word>,
  text: String,
  quoted: bool,
  piped: bool,
  heredoc: bool,
}

impl Splitter {
  fn end_word(&mut self) {
    let quoted = std::mem::take(&mut self.quoted);
    if !self.text.is_empty() {
      self.words.push(Word { text: std::mem::take(&mut self.text), plain: !quoted });
    }
  }

  fn end_segment(&mut self) {
    self.end_word();
    let heredoc = std::mem::take(&mut self.heredoc);
    if !self.words.is_empty() {
      self.segments.push(Segment {
        words: std::mem::take(&mut self.words),
        piped_in: self.piped,
        heredoc,
      });
    }
  }

  /// Ends the segment at a separator. `pipe` says whether the separator is a single pipe, which joins the next segment.
  fn separator(&mut self, pipe: bool) {
    self.end_segment();
    self.piped = pipe;
  }
}

/// The commands whose output reaches the model. A `cd`, a command whose output is discarded, and a stdin-only filter of
/// an exempt read's output bring no material, so they are dropped. `is_read` names the CharlieBot calls that are exempt
/// reads. A call whose every command is dropped keeps all its commands, so it is judged as written. `None` when the
/// call is not modelled: a subshell, a substitution, a backtick or an unclosed quote.
pub(super) fn material_commands(
  command: &str,
  is_read: fn(&[String]) -> bool,
) -> Option<Vec<Command>> {
  let commands = commands(command)?;
  let mut source_is_read = false;
  let drops: Vec<bool> = commands
    .iter()
    .map(|command| {
      if !command.piped_in {
        source_is_read = is_read(&command.words);
      }
      command.modelled
        && ((!command.piped_out && !command.shown)
          || (!command.piped_in && !command.piped_out && is_cd(&command.words))
          || (command.piped_in && source_is_read && is_stdin_filter(&command.words)))
    })
    .collect();
  if drops.iter().all(|drop| *drop) {
    return Some(commands);
  }
  Some(
    commands.into_iter().zip(drops).filter(|(_, drop)| !drop).map(|(command, _)| command).collect(),
  )
}

/// Each command of the call with its redirects read: its words, whether its output is shown, and whether it is
/// modelled.
fn commands(command: &str) -> Option<Vec<Command>> {
  let segments = command_segments(command)?;
  let piped_out: Vec<bool> =
    segments.iter().skip(1).map(|segment| segment.piped_in).chain([false]).collect();
  Some(
    segments
      .into_iter()
      .zip(piped_out)
      .map(|(segment, piped_out)| {
        let (words, shown, modelled) = split_redirects(&segment.words, segment.heredoc);
        Command { words, shown, modelled, piped_in: segment.piped_in, piped_out }
      })
      .collect(),
  )
}

/// Whether a command is a `cd` to one directory. It prints nothing; its effect is the next command's working directory.
fn is_cd(words: &[String]) -> bool {
  matches!(words, [cd, dir] if cd == "cd" && dir != "-")
}

/// Whether a command is a filter that reads only its stdin: its flags are those listed for it, each option that takes a
/// value is given one, and it names no file operand. Its output is then a selection of the material that reaches it.
fn is_stdin_filter(words: &[String]) -> bool {
  let Some((program, args)) = words.split_first() else {
    return false;
  };
  let (flags, values, operands): (&[&str], &[&str], RangeInclusive<usize>) = match program.as_str()
  {
    "head" | "tail" => (&["-q"], &["-c", "-n"], 0..=0),
    "wc" => (&["-L", "-c", "-l", "-m", "-w"], &[], 0..=0),
    "cut" => (&["-s"], &["-b", "-c", "-d", "-f"], 0..=0),
    "tr" => (&["-C", "-c", "-d", "-s"], &[], 1..=2),
    "grep" => (
      &["-E", "-F", "-H", "-I", "-c", "-h", "-i", "-n", "-o", "-q", "-s", "-v", "-w", "-x"],
      &["-A", "-B", "-C", "-e", "-m"],
      1..=1,
    ),
    _ => return false,
  };
  let mut operand_count = 0;
  let mut pattern_given = false;
  let mut args = args.iter();
  while let Some(arg) = args.next() {
    if values.contains(&arg.as_str()) {
      pattern_given |= arg.as_str() == "-e";
      if args.next().is_none() {
        return false;
      }
    } else if flags.contains(&arg.as_str()) || is_line_count_shorthand(program, arg) {
      continue;
    } else if arg.starts_with('-') && arg != "-" {
      return false;
    } else {
      operand_count += 1;
    }
  }
  let operands = if pattern_given { 0..=0 } else { operands };
  operands.contains(&operand_count)
}

/// Whether an argument is the line count of `head` or `tail` in its shorthand form (`-5`, the same as `-n 5`).
fn is_line_count_shorthand(program: &str, arg: &str) -> bool {
  matches!(program, "head" | "tail")
    && arg
      .strip_prefix('-')
      .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Where a stream of a command goes: the tool's captured stdout, the tool's captured stderr, or a file or `/dev/null`.
#[derive(Clone, Copy, PartialEq)]
enum Stream {
  Stdout,
  Stderr,
  Discarded,
}

fn redirect_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN
    .get_or_init(|| Regex::new(r"^(\d*|&)(>>?|<)(&?)(.*)$").expect("the redirect pattern is valid"))
}

/// A command's words without its redirects, whether the tool shows its output, and whether the hook models its
/// redirects. The streams are read in order, so `2>&1 >/dev/null` sends stderr to the captured stdout and discards
/// stdout. A file number beyond 2 reaches no captured stream.
fn split_redirects(words: &[Word], heredoc: bool) -> (Vec<String>, bool, bool) {
  let mut kept = Vec::new();
  let mut streams = [Stream::Stdout, Stream::Stderr];
  let mut modelled = !heredoc;
  let mut rest = words.iter();
  while let Some(word) = rest.next() {
    let Some(captures) = redirect_pattern().captures(&word.text).filter(|_| word.plain) else {
      kept.push(word.text.clone());
      continue;
    };
    let mut target = captures[4].to_string();
    if target.is_empty() {
      match rest.next() {
        Some(next) => target = next.text.clone(),
        None => {
          modelled = false;
          break;
        }
      }
    }
    if &captures[2] == "<" {
      modelled = false;
      continue;
    }
    let standard: Vec<usize> = match &captures[1] {
      "" => vec![1],
      "&" => vec![1, 2],
      digits => {
        digits.parse::<usize>().ok().filter(|fd| (1..=2).contains(fd)).into_iter().collect()
      }
    };
    if &captures[3] != "&" {
      for fd in standard {
        streams[fd - 1] = Stream::Discarded;
      }
    } else if let Ok(source) = target.parse::<usize>() {
      if (1..=2).contains(&source) {
        for fd in standard {
          streams[fd - 1] = streams[source - 1];
        }
      } else if !standard.is_empty() {
        modelled = false;
      }
    } else if target == "-" {
      for fd in standard {
        streams[fd - 1] = Stream::Discarded;
      }
    } else if captures[1].is_empty() {
      // `>&file` sends both streams to the file.
      streams = [Stream::Discarded; 2];
    } else {
      modelled = false;
    }
  }
  let shown = streams[0] != Stream::Discarded || streams[1] == Stream::Stdout;
  (kept, shown, modelled)
}

/// The segments of a Bash command: each run of words that the shell runs as one command. A list (`;`, `&&`, `||`), a
/// pipe, a background `&` or a newline outside quotes ends a segment. Quotes and escapes are removed from the words,
/// and a heredoc body joins no segment. `None` for a subshell, a substitution, a backtick or an unclosed quote.
fn command_segments(command: &str) -> Option<Vec<Segment>> {
  let chars: Vec<char> = command.chars().collect();
  let mut splitter = Splitter::default();
  let mut quote: Option<char> = None;
  let mut heredocs: Vec<String> = Vec::new();
  let mut i = 0;
  while i < chars.len() {
    let c = chars[i];
    let next = chars.get(i + 1).copied();
    if let Some(open) = quote {
      if c == open {
        quote = None;
      } else if open == '"' && matches!(c, '(' | ')' | '`') {
        return None;
      } else if open == '"' && c == '\\' && matches!(next, Some('"' | '\\' | '$' | '`')) {
        splitter.text.push(chars[i + 1]);
        i += 1;
      } else {
        splitter.text.push(c);
      }
      i += 1;
      continue;
    }
    match c {
      '\'' | '"' => {
        quote = Some(c);
        splitter.quoted = true;
      }
      '(' | ')' | '`' => return None,
      '\\' if next == Some('\n') => i += 1,
      '\\' if next.is_some() => {
        splitter.text.push(chars[i + 1]);
        splitter.quoted = true;
        i += 1;
      }
      ' ' | '\t' => splitter.end_word(),
      ';' => splitter.separator(false),
      '|' if next == Some('|') => {
        splitter.separator(false);
        i += 1;
      }
      '|' => splitter.separator(true),
      '&' if next == Some('&') => {
        splitter.separator(false);
        i += 1;
      }
      // `2>&1` and `&>file` are redirections, not a background operator.
      '&' if next == Some('>') || (i > 0 && chars[i - 1] == '>') => splitter.text.push(c),
      '&' => splitter.separator(false),
      '<'
        if next == Some('<')
          && chars.get(i + 2) != Some(&'<')
          && (i == 0 || chars[i - 1] != '<') =>
      {
        let delimiter = heredoc_delimiter(&chars, i + 2);
        if delimiter.is_empty() {
          return None;
        }
        heredocs.push(delimiter);
        splitter.text.push_str("<<");
        splitter.heredoc = true;
        i += 1;
      }
      '\n' => {
        splitter.separator(false);
        let mut resume = i + 1;
        for delimiter in heredocs.drain(..) {
          resume = skip_heredoc_body(&chars, resume, &delimiter);
        }
        i = resume;
        continue;
      }
      _ => splitter.text.push(c),
    }
    i += 1;
  }
  if quote.is_some() {
    return None;
  }
  splitter.end_segment();
  Some(splitter.segments)
}

/// The delimiter word of a heredoc whose operator ends before `start`: an optional `-`, blanks, an optional quote,
/// then the word.
fn heredoc_delimiter(chars: &[char], start: usize) -> String {
  let mut j = start;
  if chars.get(j) == Some(&'-') {
    j += 1;
  }
  while matches!(chars.get(j), Some(' ' | '\t')) {
    j += 1;
  }
  if matches!(chars.get(j), Some('\'' | '"')) {
    j += 1;
  }
  chars[j..]
    .iter()
    .take_while(|&&c| {
      !c.is_whitespace() && !matches!(c, '\'' | '"' | ';' | '&' | '|' | '<' | '>' | '(' | ')')
    })
    .collect()
}

/// The index after the delimiter line of a heredoc body that starts at `start`. The body runs to the end of the
/// command when no delimiter line closes it.
fn skip_heredoc_body(chars: &[char], start: usize, delimiter: &str) -> usize {
  let mut line_start = start;
  while line_start < chars.len() {
    let line_end = chars[line_start..]
      .iter()
      .position(|&c| c == '\n')
      .map_or(chars.len(), |offset| line_start + offset);
    let line: String = chars[line_start..line_end].iter().collect();
    line_start = line_end + 1;
    if line.trim() == delimiter {
      break;
    }
  }
  line_start.min(chars.len())
}
