//! The positional parameters of a script or `-c` text: the arguments of the call that starts it.

use super::command::{self as words, base_name};

/// The words that stand for all arguments of a call.
pub(super) const ALL_WORDS: &[&str] = &["$@", "${@}", "$*", "${*}"];

#[derive(Clone, Default)]
pub(super) struct Params {
  /// Each argument with the values it can stand for; an empty list is a value the guard cannot know. `None` where no
  /// call is known.
  args: Option<Vec<Vec<String>>>,
  /// The lines of the text's function definitions, where `$1` is an argument of the function.
  functions: Vec<(usize, usize)>,
  in_function: bool,
}

impl Params {
  /// The parameters of `text`, started with `args`.
  pub(super) fn new(args: Vec<Vec<String>>, text: &str) -> Self {
    Self { args: Some(args), functions: function_lines(text), in_function: false }
  }

  /// Moves to the command on `line`.
  pub(super) fn at_line(&mut self, line: usize) {
    self.in_function = self.functions.iter().any(|(first, last)| (*first..=*last).contains(&line));
  }

  /// All arguments, or `None` where the guard does not know them.
  pub(super) fn args(&self) -> Option<&[Vec<String>]> {
    self.args.as_deref().filter(|_| !self.in_function)
  }

  /// Drops the arguments after a command that renumbers or replaces them.
  pub(super) fn forget(&mut self) {
    self.args = None;
  }
}

/// Whether `set` with `args` replaces the positional parameters: it has `--` or an operand that no `-o` takes.
pub(super) fn set_replaces(args: &[String]) -> bool {
  let mut words = args.iter();
  while let Some(word) = words.next() {
    if word == "--" || !word.starts_with(['-', '+']) {
      return true;
    }
    if word.ends_with('o') {
      words.next();
    }
  }
  false
}

/// Where the positional parameters start in `argv`, a shell that reads its text from `-c` or from stdin, or `None` when
/// `argv` is no shell. After `-c` the text comes first and then `$0`.
pub(super) fn shell_text_args(argv: &[String]) -> Option<usize> {
  if !words::SHELLS.contains(&base_name(argv.first()?)) {
    return None;
  }
  let option =
    |arg: &String, letter| arg.starts_with('-') && !arg.starts_with("--") && arg.contains(letter);
  let start = match argv.iter().skip(1).position(|arg| option(arg, 'c')) {
    Some(flag) => flag + 4,
    None => {
      let flag = argv.iter().skip(1).position(|arg| option(arg, 's'));
      match flag {
        Some(flag) if argv.get(flag + 2).is_some_and(|arg| arg == "--") => flag + 3,
        Some(flag) => flag + 2,
        None => argv.len(),
      }
    }
  };
  Some(start.min(argv.len()))
}

/// The first and last line of each function definition of `text`: a `name()` or `function name` line, up to the closing
/// brace at its indentation.
fn function_lines(text: &str) -> Vec<(usize, usize)> {
  let lines: Vec<&str> = text.lines().collect();
  let indent = |line: &str| line.len() - line.trim_start().len();
  let header = |line: &str| {
    let line = line.trim_start();
    let name =
      line.find(|c: char| !c.is_ascii_alphanumeric() && !"_-:".contains(c)).unwrap_or(line.len());
    line.starts_with("function ") || (name > 0 && line[name..].trim_start().starts_with("()"))
  };
  let mut found = Vec::new();
  for (at, line) in lines.iter().enumerate().filter(|(_, line)| header(line)) {
    let end = if line.trim_end().ends_with('}') {
      at
    } else {
      (at + 1..lines.len())
        .find(|&end| lines[end].trim_start().starts_with('}') && indent(lines[end]) == indent(line))
        .unwrap_or(lines.len() - 1)
    };
    found.push((at + 1, end + 1));
  }
  found
}
