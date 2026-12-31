//! The one shell lexer. It reads a shell text into its simple commands, for the scan guard, the kill guard, the kill-signal
//! check and the wait guard.
//!
//! Each command keeps its words, with quotes and escapes removed, its redirections, the text on its stdin when it has a
//! heredoc or a here-string, the subshell scope it runs in, and the line its first word is on. A `$(...)` or backtick
//! body is a command of its own, and so is a subshell `(...)`. A `${...}` parameter expansion, nesting included, is part
//! of the word that holds it, so a `)` or `(` in its pattern is no group or case-arm bracket. A `case` arm's pattern is
//! no command, so the reader reads through the arm's `)`. A heredoc body is data, except that an unquoted delimiter runs
//! the body's substitutions; `Bodies::Script` also reads the body of a heredoc that a shell or `ssh` runs as a script.
//! An unclosed quote, a `)` that opens nothing, and a `case` without its `esac` are errors.

pub mod backtick;
mod body_span;
mod expansion;
mod pipe;
mod sites;

use std::mem;
use std::ops::Range;

use charliebot_core::ssh::SSH_PROGRAM;
use expansion::{Marks, expansion_starts, has_unescaped_expansion};

/// Stands in for a command substitution inside a word. The shell fills in the word's value only when it runs the text.
pub const SUBSTITUTION: char = '\u{2}';

/// The shell interpreters. A shell's `-c` argument is a command text, and the kill check reads a script whose shebang
/// names one of these.
pub const SHELLS: &[&str] = &["bash", "dash", "ksh", "sh", "zsh"];

/// The wrappers that run the command named by one of their arguments.
pub const WRAPPERS: &[&str] = &[
  "builtin", "command", "env", "exec", "ionice", "nice", "nohup", "setsid", "stdbuf", "sudo",
  "time", "timeout", "watch", "xargs",
];

/// The reserved words that can stand before a command word.
const KEYWORDS: &[&str] =
  &["!", "{", "}", "do", "done", "elif", "else", "fi", "if", "then", "until", "while"];

/// How a heredoc body reads: as text, or, when a shell or `ssh` runs it, as a script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bodies {
  Data,
  Script,
}

/// One redirection of a simple command: its operator (`>`, `>>`, `2>`, `&>`, `<>`, ...) and its target word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
  pub operator: String,
  pub target: String,
}

/// A heredoc whose delimiter has no quoting and whose body holds an unescaped backtick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacktickHeredoc {
  pub delimiter: String,
  /// Whether the opener is `<<-`.
  pub strips_tabs: bool,
}

/// One simple command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
  /// The words from the first word on, leading assignments included, with quotes and escapes removed.
  pub words: Vec<String>,
  /// Whether each word holds a `$` or a backtick inside double quotes, which the local shell expands before the
  /// command runs. Parallel to `words`.
  pub expansions: Vec<bool>,
  /// The byte offset in each word of every expansion the local shell runs, quoted or not: a `$` that no escape or
  /// single quote makes text, or the `SUBSTITUTION` of a `$(...)` or backtick. Parallel to `words`.
  pub expansion_sites: Vec<Vec<usize>>,
  /// The scope id of each `$(...)` and backtick substitution that a word holds. The commands of such a substitution
  /// hand their output to this command.
  pub substitutions: Vec<usize>,
  /// The words and redirect targets that hold a `$` the local shell reads as text: escaped or single-quoted.
  pub literal_dollars: Vec<String>,
  /// Whether a quoted, escaped or redirected loop keyword stands first, so that bash runs it as a command.
  pub disguised_keyword: bool,
  pub redirects: Vec<Redirect>,
  /// The text on the command's stdin: its heredoc body, or its here-string. A `<<-` body has its leading tabs removed.
  pub stdin: Option<String>,
  /// Whether any attached unquoted heredoc body has an unescaped `$` or backtick expansion.
  pub heredoc_expansions: bool,
  /// The character range of the heredoc body in the text, when `body_span` is sure of where it ends.
  pub heredoc_body: Option<Range<usize>>,
  /// The subshells the command runs in. A fresh id marks each parenthesized or substituted command list.
  pub scope: Vec<usize>,
  /// Whether a `|` joins this command to the one before it, so its stdin is that command's stdout. `||` and the
  /// other list separators do not set it.
  pub piped: bool,
  /// Whether a single `&` ends this command, so it runs in a subshell of its own.
  pub background: bool,
  /// The line the first word is on.
  pub line: usize,
}

/// The commands of one text, and whether the text holds a `case` construct.
pub struct Lexed {
  pub commands: Vec<Command>,
  pub saw_case: bool,
}

/// The commands of `text`, whose first line is line `first_line` of its file, in the order each one ends.
pub fn lex(text: &str, first_line: usize, bodies: Bodies) -> Result<Lexed, String> {
  let mut reader = Reader::new(text, first_line, bodies);
  reader.read_list(None)?;
  let mut commands: Vec<Command> = reader.done.into_iter().map(|(_, command)| command).collect();
  if reader.unsure_bodies {
    commands.iter_mut().for_each(|command| command.heredoc_body = None);
  }
  Ok(Lexed { commands, saw_case: reader.saw_case })
}

/// The simple commands of `text`, substitutions, subshells and heredoc bodies included, in the order each one ends.
pub fn commands(text: &str) -> Result<Vec<Command>, String> {
  Ok(lex(text, 1, Bodies::Data)?.commands)
}

/// The name of a command word without its directory.
pub fn base_name(text: &str) -> &str {
  text.rsplit_once('/').map_or(text, |(_, name)| name)
}

/// The index of the command word: the first word that is neither an assignment nor a reserved word.
pub fn command_start(words: &[String]) -> Option<usize> {
  words.iter().position(|word| !is_assignment(word) && !KEYWORDS.contains(&word.as_str()))
}

/// Whether a word is a variable assignment, `NAME=value`.
pub fn is_assignment(text: &str) -> bool {
  let Some((name, _)) = text.split_once('=') else {
    return false;
  };
  let mut chars = name.chars();
  chars.next().is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
    && chars.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// Whether a command runs the text it is given as a script: a shell, or `ssh`, which hands its input to a remote shell.
fn runs_script(words: &[String]) -> bool {
  let runner = |word: &str| SHELLS.contains(&base_name(word)) || base_name(word) == SSH_PROGRAM;
  let Some(start) = command_start(words) else {
    return false;
  };
  let name = &words[start];
  runner(name)
    || (WRAPPERS.contains(&base_name(name)) && words[start + 1..].iter().any(|word| runner(word)))
}

/// What the next finished word is for: a command word, a redirection's target, or a here-string that becomes stdin.
#[derive(Clone, PartialEq, Eq)]
enum Operand {
  Word,
  Redirect(String),
  Stdin,
}

/// The words of one simple command in the making, and the id that names it until it ends.
#[derive(Default)]
struct Simple {
  id: usize,
  line: usize,
  words: Vec<String>,
  expansions: Vec<bool>,
  expansion_sites: Vec<Vec<usize>>,
  substitutions: Vec<usize>,
  literal_dollars: Vec<String>,
  disguised_keyword: bool,
  redirects: Vec<Redirect>,
  stdin: Option<String>,
  heredoc_expansions: bool,
  heredoc_body: Option<Range<usize>>,
  background: bool,
}

/// The `case` constructs whose arms the reader is inside, whether the next word is an arm's pattern, and whether that
/// pattern word follows a `(` or `|`, so that it is a pattern word even when it reads `esac`.
#[derive(Default)]
struct Arms {
  open: usize,
  pattern: bool,
  separated: bool,
}

/// A heredoc whose body starts on the line after its opener.
struct Heredoc {
  delimiter: String,
  /// Whether the delimiter is plain, so the body may get a span.
  plain: bool,
  /// Whether the delimiter is unquoted, so the body's substitutions run.
  expands: bool,
  /// Whether the opener is `<<-`, which strips leading tabs from each body line before the delimiter test.
  strips_tabs: bool,
  /// Whether the command the opener belongs to runs the body as a script.
  runs_script: bool,
  /// The id of the simple command that opened it.
  owner: usize,
}

struct Reader {
  chars: Vec<char>,
  /// The index in `chars` of each newline, ascending.
  newlines: Vec<usize>,
  /// The line of `chars[0]`.
  first_line: usize,
  bodies: Bodies,
  pos: usize,
  heredocs: Vec<Heredoc>,
  /// The finished simple commands with their ids, so a heredoc body finds the command that opened it.
  done: Vec<(usize, Command)>,
  next_id: usize,
  /// Whether this text contains a `case` construct, which the kill guard treats as unparseable.
  saw_case: bool,
  /// The first `BacktickHeredoc` read. It is kept here, not on a command, because a heredoc after `)` has none.
  backtick_heredoc: Option<BacktickHeredoc>,
  operand: Operand,
  /// The `case` state of the list being read. A nested list keeps its own and restores this one when it ends.
  arms: Arms,
  /// The subshells the list being read runs in, outermost first, and the id the next one takes.
  scope: Vec<usize>,
  next_scope_id: usize,
  /// The scope id of the substitution that closed last, until the word that holds it takes it.
  closed_scope: Option<usize>,
  /// The expansions of the word being built. A nested list reads its own words, so each descent clears the marks and
  /// restores them after.
  marks: Marks,
  /// Whether the next finished command is the right side of a `|` (or `|&`), so its stdin is the left side's stdout.
  piped_pending: bool,
  /// Whether the reader may have taken for a heredoc body lines that bash runs: after a `((`, where bash reads `<<` as a
  /// shift, or after a heredoc still pending when its substitution closes, whose body bash does not read in backticks.
  /// No command then gets a body span, since the lines in the lost body are no command of the result.
  unsure_bodies: bool,
}

impl Reader {
  fn new(text: &str, first_line: usize, bodies: Bodies) -> Self {
    let chars: Vec<char> = text.chars().collect();
    let newlines = chars
      .iter()
      .enumerate()
      .filter(|(_, character)| **character == '\n')
      .map(|(at, _)| at)
      .collect();
    Reader {
      chars,
      newlines,
      first_line,
      bodies,
      pos: 0,
      heredocs: Vec::new(),
      done: Vec::new(),
      next_id: 0,
      saw_case: false,
      backtick_heredoc: None,
      operand: Operand::Word,
      arms: Arms::default(),
      scope: Vec::new(),
      next_scope_id: 1,
      closed_scope: None,
      marks: Marks::default(),
      piped_pending: false,
      unsure_bodies: false,
    }
  }

  /// A reader for a heredoc body that the list being read holds. It shares the subshell scope and the scope ids.
  fn nested(&self, body: &str, first_line: usize) -> Reader {
    let mut reader = Reader::new(body, first_line, self.bodies);
    reader.scope = self.scope.clone();
    reader.next_scope_id = self.next_scope_id;
    reader
  }

  /// Keeps what a nested reader of a heredoc body read: its commands, its `case` flag, its backtick heredoc and its
  /// scope ids.
  fn absorb(&mut self, nested: Reader) {
    self.saw_case |= nested.saw_case;
    self.backtick_heredoc = self.backtick_heredoc.take().or(nested.backtick_heredoc);
    self.next_scope_id = nested.next_scope_id;
    self.done.extend(nested.done);
  }

  /// The line of the character at index `at`.
  fn line_at(&self, at: usize) -> usize {
    self.first_line + self.newlines.partition_point(|&newline| newline < at)
  }

  fn bump(&mut self) -> Option<char> {
    let character = self.chars.get(self.pos).copied();
    if character.is_some() {
      self.pos += 1;
    }
    character
  }

  fn peek(&self) -> Option<char> {
    self.chars.get(self.pos).copied()
  }

  fn fresh_id(&mut self) -> usize {
    self.next_id += 1;
    self.next_id
  }

  fn new_simple(&mut self) -> Simple {
    Simple { id: self.fresh_id(), ..Simple::default() }
  }

  fn fresh_scope_id(&mut self) -> usize {
    let id = self.next_scope_id;
    self.next_scope_id += 1;
    id
  }

  /// Runs `inner` — a descent into a nested command list or expansion — with the word-expansion mark cleared, and
  /// restores the mark after: the nested words track marks of their own.
  fn nested_flag<T>(
    &mut self,
    inner: impl FnOnce(&mut Self) -> Result<T, String>,
  ) -> Result<T, String> {
    let saved = mem::take(&mut self.marks);
    let result = inner(self);
    self.marks = saved;
    result
  }

  /// Reads a substitution that the word being built holds, and marks its scope on the word.
  fn substitution(
    &mut self,
    inner: impl FnOnce(&mut Self) -> Result<(), String>,
  ) -> Result<(), String> {
    self.closed_scope = None;
    self.nested_flag(inner)?;
    self.marks.substitutions.extend(self.closed_scope.take());
    Ok(())
  }

  /// Reads commands until `close`, which is consumed, or to the end of the text when `close` is `None`. `close` is `)`
  /// inside `$(...)` and a backtick inside a backtick substitution. A substitution runs in a scope of its own, and the
  /// list restores the `case` state, the operand, the pending pipe mark and the scope it found.
  fn read_list(&mut self, close: Option<char>) -> Result<(), String> {
    let outer_arms = mem::take(&mut self.arms);
    let outer_operand = mem::replace(&mut self.operand, Operand::Word);
    let outer_piped = mem::take(&mut self.piped_pending);
    let outer_depth = self.scope.len();
    let outer_heredocs = self.heredocs.len();
    let substitution = close.map(|_| self.fresh_scope_id());
    self.scope.extend(substitution);
    let result = self.read_commands(close);
    self.closed_scope = substitution.or(self.closed_scope);
    self.unsure_bodies |= close.is_some() && self.heredocs.len() > outer_heredocs;
    self.scope.truncate(outer_depth);
    self.arms = outer_arms;
    self.operand = outer_operand;
    self.piped_pending = outer_piped;
    result
  }

  fn read_commands(&mut self, close: Option<char>) -> Result<(), String> {
    let mut words = self.new_simple();
    let mut word: Option<String> = None;
    let mut groups = 0usize;
    loop {
      let Some(character) = self.bump() else {
        if let Some(expected) = close {
          return Err(format!("the text ends before `{expected}`"));
        }
        self.end(&mut word, &mut words);
        self.check_arms_closed()?;
        return self.read_heredocs();
      };
      match character {
        ' ' | '\t' => self.finish_word(&mut word, &mut words),
        '\n' => {
          if self.arms.pattern {
            self.finish_word(&mut word, &mut words);
          } else {
            self.end(&mut word, &mut words);
            self.read_heredocs()?;
          }
        }
        '&' if self.peek() == Some('>') => self.redirect('&', &mut word, &mut words)?,
        '|' => self.pipe(&mut word, &mut words),
        '&' => self.ampersand(&mut word, &mut words),
        ';' => {
          self.end(&mut word, &mut words);
          self.arm_terminator();
        }
        '(' => {
          if self.arms.pattern {
            self.finish_word(&mut word, &mut words);
            self.arms.separated = true;
          } else {
            self.end(&mut word, &mut words);
            let rest = self.chars[self.pos..].iter().collect::<String>();
            self.unsure_bodies |= rest.trim_start_matches("\\\n").starts_with('(');
            groups += 1;
            let scope = self.fresh_scope_id();
            self.scope.push(scope);
          }
        }
        ')' => {
          self.finish_word(&mut word, &mut words);
          if self.arms.pattern {
            words.words.clear();
            words.expansions.clear();
            words.expansion_sites.clear();
            self.arms.pattern = false;
            self.arms.separated = false;
            continue;
          }
          self.end(&mut word, &mut words);
          if groups > 0 {
            groups -= 1;
            self.scope.pop();
          } else if close == Some(')') {
            self.check_arms_closed()?;
            return Ok(());
          } else {
            return Err("the text closes a `)` that it never opened".to_string());
          }
        }
        '`' => {
          if close == Some('`') {
            self.end(&mut word, &mut words);
            self.check_arms_closed()?;
            return Ok(());
          }
          self.mark_site(&word);
          placeholder(&mut word);
          self.substitution(|reader| reader.read_list(Some('`')))?;
        }
        '$' if self.peek() == Some('(') => {
          self.mark_site(&word);
          placeholder(&mut word);
          self.substitution(|reader| reader.read_dollar_paren())?;
        }
        '$' if self.peek() == Some('{') => {
          let text = self.nested_flag(|reader| reader.read_parameter_expansion())?;
          self.mark_site(&word);
          push(&mut word, '$');
          open(&mut word).push_str(&text);
        }
        '$' if expansion_starts('$', self.peek()) => self.push_expansion(&mut word),
        '<' | '>' => self.redirect(character, &mut word, &mut words)?,
        '#' if word.is_none() => self.skip_comment(),
        '\\' => match self.bump() {
          Some('\n') | None => {}
          Some(escaped) => {
            push(&mut word, escaped);
            self.marks.quoted = true;
          }
        },
        '\'' => {
          self.read_single_quoted(&mut word)?;
          self.marks.quoted = true;
        }
        '"' => {
          self.read_double_quoted(&mut word)?;
          self.marks.quoted = true;
        }
        other => push(&mut word, other),
      }
    }
  }

  fn check_arms_closed(&self) -> Result<(), String> {
    if self.arms.open > 0 {
      return Err("the text ends before `esac`".to_string());
    }
    Ok(())
  }

  /// Reads `$(...)` or `$((...))` starting with the `(` that `peek()` saw after `$`.
  ///
  /// Arithmetic `$((...))` cannot open heredocs via `<<`, so it scans balanced parentheses first and falls back to
  /// `read_list` when the inner `(` closes without a trailing `)` (e.g. `$((echo a); (echo b))`).
  fn read_dollar_paren(&mut self) -> Result<(), String> {
    self.bump();
    if self.peek() == Some('(') {
      let saved_pos = self.pos;
      let saved_commands = self.done.len();
      self.bump();
      if self.read_arithmetic()? {
        return Ok(());
      }
      self.pos = saved_pos;
      self.done.truncate(saved_commands);
    }
    self.read_list(Some(')'))
  }

  /// Reads `${...}` starting with the `{` that `peek()` saw after `$`, and returns its text from the `{` on. Each
  /// substitution the expansion runs is `SUBSTITUTION` in the text.
  ///
  /// Bash finds the expansion's closing `}` by skipping an escape's next character, a single-quoted run, and the
  /// `${...}`, `$(...)` and backtick substitutions that the expansion nests. A `(` or `)` elsewhere in the expansion,
  /// as in `${stat##*) }` or `${var%(*}`, is a pattern character, not a group bracket. A single-quoted run hides its
  /// `}` and `"`, but its substitutions still run, as they do in bash whether or not the expansion is double-quoted.
  fn read_parameter_expansion(&mut self) -> Result<String, String> {
    self.bump();
    let mut text = String::from("{");
    loop {
      let Some(character) = self.bump() else {
        return Err("the text ends before `}`".to_string());
      };
      match character {
        '\\' => {
          text.push('\\');
          if let Some(escaped) = self.bump() {
            text.push(escaped);
          }
        }
        '\'' => {
          text.push('\'');
          text.push_str(&self.read_quoted_run()?);
        }
        '"' => {
          let mut inner = None;
          self.read_double_quoted(&mut inner)?;
          text.push('"');
          text.push_str(&inner.unwrap_or_default());
          text.push('"');
        }
        '$' if self.peek() == Some('(') => {
          text.push(SUBSTITUTION);
          self.nested_flag(|reader| reader.read_dollar_paren())?;
        }
        '$' if self.peek() == Some('{') => {
          text.push('$');
          text.push_str(&self.nested_flag(|reader| reader.read_parameter_expansion())?);
        }
        '`' => {
          text.push(SUBSTITUTION);
          self.nested_flag(|reader| reader.read_list(Some('`')))?;
        }
        '}' => {
          text.push('}');
          return Ok(text);
        }
        other => text.push(other),
      }
    }
  }

  /// Reads a single-quoted run inside an expansion, arithmetic or double quotes, through its closing `'`. The run ends
  /// at the next `'`, so a `}` or `"` in it is text, but its `$(...)`, `${...}` and backtick substitutions still run.
  fn read_quoted_run(&mut self) -> Result<String, String> {
    let mut text = String::new();
    loop {
      match self.bump() {
        None => return Err("a single quote is never closed".to_string()),
        Some('\'') => {
          text.push('\'');
          return Ok(text);
        }
        Some('$') if self.peek() == Some('(') => {
          text.push(SUBSTITUTION);
          self.nested_flag(|reader| reader.read_dollar_paren())?;
        }
        Some('$') if self.peek() == Some('{') => {
          text.push('$');
          text.push_str(&self.nested_flag(|reader| reader.read_parameter_expansion())?);
        }
        Some('`') => {
          text.push(SUBSTITUTION);
          self.nested_flag(|reader| reader.read_list(Some('`')))?;
        }
        Some(character) => text.push(character),
      }
    }
  }

  /// Scans an arithmetic expansion body after `$((` up to its matching `))`, parsing any substitutions inside it.
  /// Returns `Ok(false)` if the form is not closed as arithmetic so the caller can backtrack to `$(...)`.
  fn read_arithmetic(&mut self) -> Result<bool, String> {
    let mut depth = 0usize;
    loop {
      let Some(character) = self.bump() else {
        return Ok(false);
      };
      match character {
        '(' => depth += 1,
        ')' => {
          if depth > 0 {
            depth -= 1;
          } else if self.peek() == Some(')') {
            self.bump();
            return Ok(true);
          } else {
            return Ok(false);
          }
        }
        ';' | '\n' if depth == 0 => return Ok(false),
        '$' if self.peek() == Some('(') => self.nested_flag(|reader| reader.read_dollar_paren())?,
        '$' if self.peek() == Some('{') => {
          self.nested_flag(|reader| reader.read_parameter_expansion())?;
        }
        '`' => self.nested_flag(|reader| reader.read_list(Some('`')))?,
        '\'' => {
          self.read_quoted_run()?;
        }
        '"' if !self.read_arith_double_quoted()? => return Ok(false),
        '\\' => {
          self.bump();
        }
        _ => {}
      }
    }
  }

  fn read_arith_double_quoted(&mut self) -> Result<bool, String> {
    loop {
      match self.bump() {
        None => return Ok(false),
        Some('"') => return Ok(true),
        Some('\\') => {
          self.bump();
        }
        Some('$') if self.peek() == Some('(') => {
          self.nested_flag(|reader| reader.read_dollar_paren())?
        }
        Some('$') if self.peek() == Some('{') => {
          self.nested_flag(|reader| reader.read_parameter_expansion())?;
        }
        Some('`') => self.nested_flag(|reader| reader.read_list(Some('`')))?,
        Some(_) => {}
      }
    }
  }

  /// A separator that ends a command. Inside an arm's pattern it only ends the word, so `|` joins alternatives.
  fn separate(&mut self, word: &mut Option<String>, words: &mut Simple) {
    if self.arms.pattern {
      self.finish_word(word, words);
      self.arms.separated = true;
    } else {
      self.end(word, words);
    }
  }

  /// Reads the rest of an arm's terminator after its first `;`: `;;`, `;;&` or `;&`. The next word then starts an
  /// arm's pattern.
  fn arm_terminator(&mut self) {
    match self.peek() {
      Some(';') => {
        self.bump();
        if self.peek() == Some('&') {
          self.bump();
        }
      }
      Some('&') => {
        self.bump();
      }
      _ => return,
    }
    self.arms.pattern = self.arms.open > 0;
    self.arms.separated = false;
  }

  /// Ends the simple command being read, and starts the next one. A command with no word and no redirection is no
  /// command.
  fn end(&mut self, word: &mut Option<String>, words: &mut Simple) {
    self.finish_word(word, words);
    self.operand = Operand::Word;
    let finished = mem::replace(words, self.new_simple());
    if !finished.words.is_empty() || !finished.redirects.is_empty() {
      let command = Command {
        words: finished.words,
        expansions: finished.expansions,
        expansion_sites: finished.expansion_sites,
        substitutions: finished.substitutions,
        literal_dollars: finished.literal_dollars,
        disguised_keyword: finished.disguised_keyword,
        redirects: finished.redirects,
        stdin: finished.stdin,
        heredoc_expansions: finished.heredoc_expansions,
        heredoc_body: finished.heredoc_body,
        scope: self.scope.clone(),
        piped: mem::take(&mut self.piped_pending),
        background: finished.background,
        line: finished.line,
      };
      self.done.push((finished.id, command));
    }
  }

  fn finish_word(&mut self, word: &mut Option<String>, words: &mut Simple) {
    let marks = mem::take(&mut self.marks);
    let Some(finished) = word.take() else {
      return;
    };
    words.literal_dollars.extend(marks.literal_dollar(&finished));
    words.substitutions.extend(marks.substitutions.iter().copied());
    match mem::replace(&mut self.operand, Operand::Word) {
      Operand::Redirect(operator) => {
        words.redirects.push(Redirect { operator, target: finished });
        return;
      }
      Operand::Stdin => {
        words.stdin = Some(finished);
        return;
      }
      Operand::Word => {}
    }
    if !self.arms.pattern && finished == "case" && after_keywords(&words.words) {
      self.saw_case = true;
    }
    if self.arms.open > 0
      && !self.arms.separated
      && finished == "esac"
      && after_keywords(&words.words)
    {
      self.arms.open -= 1;
      self.arms.pattern = false;
      return;
    }
    if finished == "in" && case_header(&words.words) {
      words.words.clear();
      words.expansions.clear();
      words.expansion_sites.clear();
      self.arms.open += 1;
      self.arms.pattern = true;
      self.arms.separated = false;
      return;
    }
    words.disguised_keyword |= marks.disguises_loop_keyword(&finished, !words.redirects.is_empty())
      && after_keywords(&words.words);
    if words.words.is_empty() {
      words.line = self.line_at(self.pos.saturating_sub(1));
    }
    self.arms.separated = false;
    words.words.push(finished);
    words.expansions.push(marks.expanded);
    words.expansion_sites.push(marks.sites);
  }

  /// A redirection operator and its target. A descriptor number before the operator, such as `2>`, is part of the
  /// operator, so it is not a command word.
  fn redirect(
    &mut self,
    first: char,
    word: &mut Option<String>,
    words: &mut Simple,
  ) -> Result<(), String> {
    if word
      .as_ref()
      .is_some_and(|text| !text.is_empty() && text.chars().all(|digit| digit.is_ascii_digit()))
    {
      *word = None;
    }
    self.finish_word(word, words);
    let mut operator = first.to_string();
    while let Some(next) =
      self.peek().filter(|character| matches!(*character, '<' | '>' | '&' | '|'))
    {
      operator.push(next);
      self.bump();
    }
    if operator == "<<" && self.peek() == Some('-') {
      self.bump();
      operator.push('-');
    }
    match operator.as_str() {
      "<<" => self.read_heredoc_opener(false, runs_script(&words.words), words.id),
      "<<-" => self.read_heredoc_opener(true, runs_script(&words.words), words.id),
      "<<<" => {
        self.operand = Operand::Stdin;
        Ok(())
      }
      _ => {
        self.operand = Operand::Redirect(operator);
        Ok(())
      }
    }
  }

  fn read_heredoc_opener(
    &mut self,
    strips_tabs: bool,
    runs_script: bool,
    owner: usize,
  ) -> Result<(), String> {
    while matches!(self.peek(), Some(' ' | '\t')) {
      self.bump();
    }
    let opener = self.pos;
    let mut delimiter = String::new();
    let mut expands = true;
    while let Some(character) = self.peek() {
      if matches!(character, ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')') {
        break;
      }
      self.bump();
      match character {
        '\'' | '"' => expands = false,
        '\\' => {
          expands = false;
          if let Some(escaped) = self.bump() {
            delimiter.push(escaped);
          }
        }
        _ => delimiter.push(character),
      }
    }
    if delimiter.is_empty() {
      return Err("a heredoc has no delimiter".to_string());
    }
    let written: String = self.chars[opener..self.pos].iter().collect();
    let plain = body_span::is_plain_delimiter(&delimiter, &written);
    self.heredocs.push(Heredoc { delimiter, plain, expands, strips_tabs, runs_script, owner });
    Ok(())
  }

  /// Reads the bodies of the heredocs that the finished line opened. A body runs to its delimiter line, or to the end
  /// of the text when no such line exists. It becomes the stdin of the command that opened it. A body that a shell or
  /// `ssh` runs is read as commands; any other unquoted body runs its substitutions.
  fn read_heredocs(&mut self) -> Result<(), String> {
    for heredoc in mem::take(&mut self.heredocs) {
      let body_line = self.line_at(self.pos);
      let body_start = self.pos;
      let mut body_end = None;
      let mut body = String::new();
      while self.pos < self.chars.len() {
        let start = self.pos;
        let end = self.chars[start..]
          .iter()
          .position(|&character| character == '\n')
          .map_or(self.chars.len(), |at| start + at);
        let line: String = self.chars[start..end].iter().collect();
        self.pos = end + 1;
        let candidate =
          if heredoc.strips_tabs { line.trim_start_matches('\t') } else { line.as_str() };
        if candidate == heredoc.delimiter.as_str() {
          body_end = Some(start);
          break;
        }
        body.push_str(candidate);
        body.push('\n');
      }
      self.note_backtick_heredoc(&heredoc, &body);
      let span = body_end.filter(|_| heredoc.plain).and_then(|end| {
        body_span::sure_span(body_start..end, &heredoc.delimiter, heredoc.expands, &body)
      });
      let nested = if self.bodies == Bodies::Script && heredoc.runs_script {
        let mut script = self.nested(&body, body_line);
        script.read_list(None)?;
        Some(script)
      } else if heredoc.expands {
        let mut expansions = self.nested(&body, body_line);
        expansions.read_expansions()?;
        Some(expansions)
      } else {
        None
      };
      if let Some((_, command)) = self.done.iter_mut().rev().find(|(id, _)| *id == heredoc.owner) {
        command.heredoc_expansions |= heredoc.expands && has_unescaped_expansion(&body);
        command.stdin = Some(body);
        command.heredoc_body = span;
      }
      if let Some(nested) = nested {
        self.absorb(nested);
      }
    }
    Ok(())
  }

  /// Reads the substitutions of an unquoted heredoc body. Its quotes are text, and each `$(...)` or backtick runs.
  fn read_expansions(&mut self) -> Result<(), String> {
    while let Some(character) = self.bump() {
      match character {
        '\\' => {
          self.bump();
        }
        '$' if self.peek() == Some('(') => self.nested_flag(|reader| reader.read_dollar_paren())?,
        '$' if self.peek() == Some('{') => {
          self.nested_flag(|reader| reader.read_parameter_expansion())?;
        }
        '`' => self.nested_flag(|reader| reader.read_list(Some('`')))?,
        _ => {}
      }
    }
    Ok(())
  }

  fn skip_comment(&mut self) {
    while self.peek().is_some_and(|character| character != '\n') {
      self.bump();
    }
  }

  fn read_single_quoted(&mut self, word: &mut Option<String>) -> Result<(), String> {
    let word = open(word);
    loop {
      match self.bump() {
        None => return Err("a single quote is never closed".to_string()),
        Some('\'') => return Ok(()),
        Some(character) => word.push(character),
      }
    }
  }

  fn read_double_quoted(&mut self, word: &mut Option<String>) -> Result<(), String> {
    open(word);
    loop {
      match self.bump() {
        None => return Err("a double quote is never closed".to_string()),
        Some('"') => return Ok(()),
        // Inside double quotes a backslash escapes only these characters; before any other it is text.
        Some('\\') => match self.bump() {
          Some(escaped @ ('$' | '`' | '"' | '\\')) => push(word, escaped),
          Some('\n') => {}
          Some(other) => {
            push(word, '\\');
            push(word, other);
          }
          None => return Err("a double quote is never closed".to_string()),
        },
        Some('$') if self.peek() == Some('(') => {
          self.mark_site(word);
          placeholder(word);
          self.marks.expanded |= expansion_starts('$', self.peek());
          self.substitution(|reader| reader.read_dollar_paren())?;
        }
        Some('$') if self.peek() == Some('{') => {
          self.marks.expanded |= expansion_starts('$', self.peek());
          let text = self.nested_flag(|reader| reader.read_parameter_expansion())?;
          self.mark_site(word);
          push(word, '$');
          open(word).push_str(&text);
        }
        Some('$') => {
          // A `$` the shell expands: a name or a positional or special parameter. Before any other character, and
          // before the closing quote, it is text.
          self.mark_variable(word);
          push(word, '$');
        }
        Some('`') => {
          self.mark_site(word);
          placeholder(word);
          self.marks.expanded |= expansion_starts('`', self.peek());
          self.substitution(|reader| reader.read_list(Some('`')))?;
        }
        Some(character) => push(word, character),
      }
    }
  }
}

/// Whether every word is a reserved word, so that a word after them can start a command.
fn after_keywords(words: &[String]) -> bool {
  words.iter().all(|word| KEYWORDS.contains(&word.as_str()))
}

/// Whether the words end in `case SUBJECT`, after reserved words only: the header of a `case` construct.
fn case_header(words: &[String]) -> bool {
  let Some((prefix, header)) = words.split_last_chunk::<2>() else {
    return false;
  };
  header[0] == "case" && after_keywords(prefix)
}

fn open(word: &mut Option<String>) -> &mut String {
  word.get_or_insert_with(String::new)
}

fn push(word: &mut Option<String>, character: char) {
  open(word).push(character);
}

fn placeholder(word: &mut Option<String>) {
  open(word).push(SUBSTITUTION);
}

#[cfg(test)]
mod tests {
  use super::*;

  fn words(text: &str) -> Vec<Vec<String>> {
    commands(text).expect("the text reads").into_iter().map(|command| command.words).collect()
  }

  #[test]
  fn chains_and_pipes_split_commands_and_redirections_are_dropped() {
    assert_eq!(
      words("free -g | head -2; cd ~/dir && nohup run.sh > a.log 2>&1 < /dev/null & echo started"),
      [
        vec!["free", "-g"],
        vec!["head", "-2"],
        vec!["cd", "~/dir"],
        vec!["nohup", "run.sh"],
        vec!["echo", "started"],
      ]
    );
  }

  #[test]
  fn quotes_and_escapes_are_removed_and_an_empty_quoted_value_stays() {
    let found = commands("CUDA_VISIBLE_DEVICES='' echo \"a b\" c\\ d").expect("reads");
    assert_eq!(found[0].words, ["CUDA_VISIBLE_DEVICES=", "echo", "a b", "c d"]);
  }

  #[test]
  fn a_subshell_and_a_substitution_yield_their_commands() {
    assert_eq!(words("(nohup run.sh &)"), [vec!["nohup", "run.sh"]]);
    assert_eq!(words("echo $(date +%s)"), [vec!["date", "+%s"], vec!["echo", "\u{2}"]]);
    assert_eq!(words("echo `whoami`"), [vec!["whoami"], vec!["echo", "\u{2}"]]);
  }

  #[test]
  fn a_quoted_heredoc_is_data_on_its_command_and_does_not_run_substitutions() {
    let found = commands(
      "cat > /tmp/x.py <<'EOF'\nprint('$(ssh h x)')\nCUDA_VISIBLE_DEVICES=0\nEOF\necho ok\n",
    )
    .expect("reads");
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].words, ["cat"]);
    assert_eq!(found[0].stdin.as_deref(), Some("print('$(ssh h x)')\nCUDA_VISIBLE_DEVICES=0\n"));
    assert_eq!(found[1].words, ["echo", "ok"]);
  }

  #[test]
  fn an_unquoted_heredoc_body_runs_its_substitutions_only() {
    let found = commands("cat <<EOF\nvalue $(echo inner) 'x'\nEOF\n").expect("reads");
    let names: Vec<&str> = found.iter().map(|command| command.words[0].as_str()).collect();
    assert_eq!(names, ["cat", "echo"]);
  }

  #[test]
  fn a_heredoc_operator_with_a_dash_and_a_here_string_set_stdin() {
    let found = commands(
      "ssh h bash -s <<-'EOF'\n\tCUDA_VISIBLE_DEVICES=0 run\n\tEOF\nssh h <<< 'python x'\n",
    )
    .expect("reads");
    assert_eq!(found[0].stdin.as_deref(), Some("CUDA_VISIBLE_DEVICES=0 run\n"));
    assert_eq!(found[1].stdin.as_deref(), Some("python x"));
  }

  #[test]
  fn case_arms_keep_every_body_and_substitution() {
    assert_eq!(
      words(
        "case $(echo value) in (a|b) echo first ;;& c) case $y in x) echo nested ;; esac ;& *) echo last;; esac"
      ),
      [vec!["echo", "value"], vec!["echo", "first"], vec!["echo", "nested"], vec!["echo", "last"]]
    );
    assert!(commands("case $x in a) ;; esac; echo ok)").is_err());
    assert!(commands("echo ok)").is_err());
    assert!(commands("case $x in a) echo ok").is_err());
    assert_eq!(
      words("echo $(case $x in a) echo ok;; esac)"),
      [vec!["echo", "ok"], vec!["echo", "\u{2}"]]
    );
  }

  #[test]
  fn an_unterminated_quote_is_an_error() {
    assert!(commands("echo 'x").unwrap_err().contains("never closed"));
    assert!(commands("echo $(ls").unwrap_err().contains("before `)`"));
  }
}
