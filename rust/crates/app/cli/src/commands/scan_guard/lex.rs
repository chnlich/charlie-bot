//! Splits a shell text into the simple commands it runs, for the ssh GPU guard.
//!
//! Each command keeps every word it has, leading assignments included, with quotes and escapes removed. A `$(...)` or
//! backtick body yields its own commands, and so does a subshell `(...)`. A heredoc body, or a here-string, is the
//! stdin of the command that opens it, so the caller decides whether that text is a script to read. An unquoted
//! heredoc body also yields the commands of its substitutions. Case patterns are not commands, but their substitutions
//! and every arm body are read.

/// Stands in for a substitution inside a word, so a word that runs one is never empty.
pub(super) const SUBSTITUTION: char = '\u{2}';

/// One redirection of a simple command: its operator (`>`, `>>`, `2>`, `&>`, `<>`, ...) and its target word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
  pub operator: String,
  pub target: String,
}

/// One simple command: its words from the first word on, its redirections, and the text on its stdin when it has a
/// heredoc or here-string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
  pub words: Vec<String>,
  pub redirects: Vec<Redirect>,
  pub stdin: Option<String>,
  /// The nested subshells this command runs in. A fresh id marks each parenthesized or substituted command list.
  pub scope: Vec<usize>,
}

/// Every simple command in `text`, substitutions and subshells included, in the order each one ends.
pub fn commands(text: &str) -> Result<Vec<Command>, String> {
  let mut lexer = Lexer::new(text, 1);
  lexer.list(None)?;
  Ok(lexer.done.into_iter().map(|(_, command)| command).collect())
}

/// What the next finished word is for: a command word, a redirection target, or a here-string that becomes stdin.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
  Word,
  Redirect,
  Stdin,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseArm {
  Pattern,
  PatternWord,
  Body,
}

/// A heredoc whose body starts on the line after its opener.
struct Heredoc {
  delimiter: String,
  /// Whether the delimiter is quoted, so the body's substitutions do not run.
  quoted: bool,
  /// Whether the opener is `<<-`, which strips leading tabs before the delimiter test.
  strips_tabs: bool,
  /// The id of the simple command that opened it.
  owner: usize,
}

struct Lexer {
  chars: Vec<char>,
  pos: usize,
  /// Finished commands with their ids, so a heredoc body finds the command that opened it.
  done: Vec<(usize, Command)>,
  next_id: usize,
  /// The simple command being built, and its id.
  id: usize,
  words: Vec<String>,
  redirects: Vec<Redirect>,
  /// The operator of the redirection whose target word is being read.
  pending_operator: Option<String>,
  stdin: Option<String>,
  /// The word being built.
  word: Option<String>,
  word_quoted: bool,
  pending: Pending,
  heredocs: Vec<Heredoc>,
  cases: Vec<CaseArm>,
  scope: Vec<usize>,
  next_scope_id: usize,
}

impl Lexer {
  fn new(text: &str, first_id: usize) -> Self {
    Lexer {
      chars: text.chars().collect(),
      pos: 0,
      done: Vec::new(),
      next_id: first_id + 1,
      id: first_id,
      words: Vec::new(),
      redirects: Vec::new(),
      pending_operator: None,
      stdin: None,
      word: None,
      word_quoted: false,
      pending: Pending::Word,
      heredocs: Vec::new(),
      cases: Vec::new(),
      scope: Vec::new(),
      next_scope_id: 1,
    }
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
    let id = self.next_id;
    self.next_id += 1;
    id
  }

  fn fresh_scope_id(&mut self) -> usize {
    let id = self.next_scope_id;
    self.next_scope_id += 1;
    id
  }

  fn push(&mut self, character: char) {
    self.word.get_or_insert_with(String::new).push(character);
  }

  fn finish_word(&mut self) {
    let Some(word) = self.word.take() else {
      return;
    };
    let quoted = std::mem::replace(&mut self.word_quoted, false);
    match self.pending {
      Pending::Word => {
        let pattern = self.in_pattern();
        if !self.cases.is_empty()
          && !quoted
          && word == "esac"
          && (self.cases.last() == Some(&CaseArm::Pattern)
            || !pattern && self.words.iter().all(|word| super::command::KEYWORDS.contains(&word.as_str())))
        {
          self.cases.pop();
          self.words.clear();
        } else if !pattern && !quoted && word == "in" && self.case_header() {
          self.words.clear();
          self.cases.push(CaseArm::Pattern);
        } else if !pattern {
          self.words.push(word);
        } else {
          *self.cases.last_mut().expect("pattern is true, so a case arm is open") = CaseArm::PatternWord;
        }
      }
      Pending::Redirect => {
        self.pending = Pending::Word;
        let operator = self.pending_operator.take().expect("a redirect target follows its operator");
        self.redirects.push(Redirect { operator, target: word });
      }
      Pending::Stdin => {
        self.pending = Pending::Word;
        self.stdin = Some(word);
      }
    }
  }

  fn in_pattern(&self) -> bool {
    matches!(self.cases.last(), Some(CaseArm::Pattern | CaseArm::PatternWord))
  }

  fn case_header(&self) -> bool {
    let Some((prefix, header)) = self.words.split_last_chunk::<2>() else {
      return false;
    };
    header[0] == "case" && prefix.iter().all(|word| super::command::KEYWORDS.contains(&word.as_str()))
  }

  fn end_simple(&mut self) {
    self.finish_word();
    // A redirection or here-string whose target never came ends with this command.
    self.pending = Pending::Word;
    self.pending_operator = None;
    let words = std::mem::take(&mut self.words);
    let redirects = std::mem::take(&mut self.redirects);
    let stdin = self.stdin.take();
    if !words.is_empty() || !redirects.is_empty() {
      self.done.push((self.id, Command { words, redirects, stdin, scope: self.scope.clone() }));
    }
    self.id = self.fresh_id();
  }

  /// Reads commands until `close`, which is consumed: `)` inside `$(...)`, a backtick inside a backtick substitution.
  /// With no `close`, reads to the end of the text.
  fn list(&mut self, close: Option<char>) -> Result<(), String> {
    let mut depth = 0usize;
    loop {
      let Some(character) = self.bump() else {
        return match close {
          Some(expected) => Err(format!("the text ends before `{expected}`")),
          None => {
            self.end_simple();
            if !self.cases.is_empty() {
              return Err("the text ends before `esac`".to_string());
            }
            self.read_heredocs()
          }
        };
      };
      match character {
        ' ' | '\t' => self.finish_word(),
        '\n' => {
          self.end_simple();
          self.read_heredocs()?;
        }
        ';' => {
          self.end_simple();
          if !self.cases.is_empty() && matches!(self.peek(), Some(';' | '&')) {
            let next = self.bump();
            if next == Some(';') && self.peek() == Some('&') {
              self.bump();
            }
            *self.cases.last_mut().expect("the check above found cases non-empty") = CaseArm::Pattern;
          }
        }
        '|' if self.in_pattern() => {
          self.finish_word();
          if let Some(arm @ (CaseArm::Pattern | CaseArm::PatternWord)) = self.cases.last_mut() {
            *arm = CaseArm::PatternWord;
          } else {
            return Err("a case pattern follows `esac`".to_string());
          }
        }
        '|' => self.end_simple(),
        '&' => {
          if self.peek() == Some('>') {
            self.redirect('&')?;
          } else {
            self.end_simple();
          }
        }
        '(' if self.in_pattern() => {
          self.finish_word();
          if let Some(arm @ (CaseArm::Pattern | CaseArm::PatternWord)) = self.cases.last_mut() {
            *arm = CaseArm::PatternWord;
          } else {
            return Err("a case pattern follows `esac`".to_string());
          }
        }
        '(' => {
          self.end_simple();
          depth += 1;
          let scope = self.fresh_scope_id();
          self.scope.push(scope);
        }
        ')' => {
          self.finish_word();
          if self.in_pattern() {
            *self.cases.last_mut().expect("in_pattern() is true, so a case arm is open") = CaseArm::Body;
            continue;
          }
          self.end_simple();
          if depth > 0 {
            depth -= 1;
            self.scope.pop().expect("a parenthesized command has a scope");
          } else if close == Some(')') {
            if !self.cases.is_empty() {
              return Err("the text ends before `esac`".to_string());
            }
            return Ok(());
          } else {
            return Err("the text closes a `)` that it never opened".to_string());
          }
        }
        '`' => {
          if close == Some('`') {
            self.end_simple();
            if !self.cases.is_empty() {
              return Err("the text ends before `esac`".to_string());
            }
            return Ok(());
          }
          self.push(SUBSTITUTION);
          self.substitution('`')?;
        }
        '$' => self.dollar()?,
        '<' | '>' => self.redirect(character)?,
        '#' if self.word.is_none() => self.skip_comment(),
        '\\' => match self.bump() {
          Some('\n') | None => {}
          Some(escaped) => {
            self.word_quoted = true;
            self.push(escaped);
          }
        },
        '\'' => self.single_quoted()?,
        '"' => self.double_quoted()?,
        other => self.push(other),
      }
    }
  }

  /// Reads the text after a `$`: a `$(...)` substitution, a `${...}` expansion, or a plain `$`.
  fn dollar(&mut self) -> Result<(), String> {
    match self.peek() {
      Some('(') => {
        self.bump();
        self.push(SUBSTITUTION);
        self.substitution(')')
      }
      Some('{') => {
        self.bump();
        self.push('$');
        self.push('{');
        self.parameter()
      }
      _ => {
        self.push('$');
        Ok(())
      }
    }
  }

  /// Reads a `${...}` expansion's text up to its matching `}`. Its substitutions yield their commands.
  fn parameter(&mut self) -> Result<(), String> {
    let mut depth = 1usize;
    loop {
      let Some(character) = self.bump() else {
        return Err("the text ends before `}`".to_string());
      };
      match character {
        '{' => {
          depth += 1;
          self.push('{');
        }
        '}' => {
          self.push('}');
          depth -= 1;
          if depth == 0 {
            return Ok(());
          }
        }
        '$' => self.dollar()?,
        '`' => {
          self.push(SUBSTITUTION);
          self.substitution('`')?;
        }
        '\\' => {
          self.push('\\');
          if let Some(escaped) = self.bump() {
            self.push(escaped);
          }
        }
        other => self.push(other),
      }
    }
  }

  /// Reads a nested command list that a substitution holds, keeping the words and heredocs of the command around it.
  fn substitution(&mut self, close: char) -> Result<(), String> {
    let saved_id = self.id;
    let saved_words = std::mem::take(&mut self.words);
    let saved_redirects = std::mem::take(&mut self.redirects);
    let saved_pending_operator = self.pending_operator.take();
    let saved_stdin = self.stdin.take();
    let saved_word = self.word.take();
    let saved_word_quoted = std::mem::replace(&mut self.word_quoted, false);
    let saved_pending = std::mem::replace(&mut self.pending, Pending::Word);
    let saved_heredocs = std::mem::take(&mut self.heredocs);
    let saved_cases = std::mem::take(&mut self.cases);
    let saved_scope = self.scope.clone();
    let scope = self.fresh_scope_id();
    self.scope.push(scope);
    self.id = self.fresh_id();
    let result = self.list(Some(close));
    self.id = saved_id;
    self.words = saved_words;
    self.redirects = saved_redirects;
    self.pending_operator = saved_pending_operator;
    self.stdin = saved_stdin;
    self.word = saved_word;
    self.word_quoted = saved_word_quoted;
    self.pending = saved_pending;
    self.heredocs = saved_heredocs;
    self.cases = saved_cases;
    self.scope = saved_scope;
    result
  }

  fn single_quoted(&mut self) -> Result<(), String> {
    self.word_quoted = true;
    self.word.get_or_insert_with(String::new);
    loop {
      match self.bump() {
        None => return Err("a single quote is never closed".to_string()),
        Some('\'') => return Ok(()),
        Some(character) => self.push(character),
      }
    }
  }

  fn double_quoted(&mut self) -> Result<(), String> {
    self.word_quoted = true;
    self.word.get_or_insert_with(String::new);
    loop {
      match self.bump() {
        None => return Err("a double quote is never closed".to_string()),
        Some('"') => return Ok(()),
        Some('\\') => match self.bump() {
          Some(escaped @ ('$' | '`' | '"' | '\\')) => self.push(escaped),
          Some('\n') => {}
          Some(other) => {
            self.push('\\');
            self.push(other);
          }
          None => return Err("a double quote is never closed".to_string()),
        },
        Some('$') => self.dollar()?,
        Some('`') => {
          self.push(SUBSTITUTION);
          self.substitution('`')?;
        }
        Some(character) => self.push(character),
      }
    }
  }

  /// A redirection operator and its target. A descriptor number before the operator is no command word.
  fn redirect(&mut self, first: char) -> Result<(), String> {
    let descriptor =
      self.word.as_ref().is_some_and(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()));
    if descriptor {
      self.word = None;
    } else {
      self.finish_word();
    }
    let mut operator = String::from(first);
    while let Some(next) = self.peek().filter(|c| matches!(*c, '<' | '>' | '&')) {
      operator.push(next);
      self.bump();
    }
    if operator == "<<" && self.peek() == Some('-') {
      self.bump();
      operator.push('-');
    }
    match operator.as_str() {
      "<<" => self.heredoc_opener(false),
      "<<-" => self.heredoc_opener(true),
      "<<<" => {
        self.pending = Pending::Stdin;
        Ok(())
      }
      _ => {
        self.pending = Pending::Redirect;
        self.pending_operator = Some(operator);
        Ok(())
      }
    }
  }

  fn heredoc_opener(&mut self, strips_tabs: bool) -> Result<(), String> {
    while matches!(self.peek(), Some(' ' | '\t')) {
      self.bump();
    }
    let mut delimiter = String::new();
    let mut quoted = false;
    while let Some(character) = self.peek() {
      if matches!(character, ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')') {
        break;
      }
      self.bump();
      match character {
        '\'' | '"' => quoted = true,
        '\\' => {
          quoted = true;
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
    self.heredocs.push(Heredoc { delimiter, quoted, strips_tabs, owner: self.id });
    Ok(())
  }

  /// Reads the bodies of the heredocs that the finished line opened. A body runs to its delimiter line, or to the end
  /// of the text. It becomes the stdin of the command that opened it.
  fn read_heredocs(&mut self) -> Result<(), String> {
    for heredoc in std::mem::take(&mut self.heredocs) {
      let mut body = String::new();
      while self.pos < self.chars.len() {
        let start = self.pos;
        let end = self.chars[start..].iter().position(|&c| c == '\n').map_or(self.chars.len(), |at| start + at);
        let line: String = self.chars[start..end].iter().collect();
        self.pos = (end + 1).min(self.chars.len());
        let candidate = if heredoc.strips_tabs { line.trim_start_matches('\t') } else { line.as_str() };
        if candidate == heredoc.delimiter {
          break;
        }
        body.push_str(candidate);
        body.push('\n');
      }
      if !heredoc.quoted {
        self.expansions(&body)?;
      }
      if let Some((_, command)) = self.done.iter_mut().rev().find(|(id, _)| *id == heredoc.owner) {
        command.stdin = Some(body);
      }
    }
    Ok(())
  }

  /// Reads the substitutions of an unquoted heredoc body, whose quotes are text. Their commands join this list.
  fn expansions(&mut self, body: &str) -> Result<(), String> {
    let mut inner = Lexer::new(body, self.next_id);
    inner.next_scope_id = self.next_scope_id;
    inner.scope = self.scope.clone();
    while let Some(character) = inner.bump() {
      match character {
        '\\' => {
          inner.bump();
        }
        '$' => inner.dollar()?,
        '`' => {
          inner.push(SUBSTITUTION);
          inner.substitution('`')?;
        }
        _ => {}
      }
    }
    self.next_id = inner.next_id;
    self.next_scope_id = inner.next_scope_id;
    self.done.extend(inner.done);
    Ok(())
  }

  fn skip_comment(&mut self) {
    while self.peek().is_some_and(|character| character != '\n') {
      self.bump();
    }
  }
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
      [vec!["free", "-g"], vec!["head", "-2"], vec!["cd", "~/dir"], vec!["nohup", "run.sh"], vec!["echo", "started"],]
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
    let found =
      commands("cat > /tmp/x.py <<'EOF'\nprint('$(ssh h x)')\nCUDA_VISIBLE_DEVICES=0\nEOF\necho ok\n").expect("reads");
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
    let found =
      commands("ssh h bash -s <<-'EOF'\n\tCUDA_VISIBLE_DEVICES=0 run\n\tEOF\nssh h <<< 'python x'\n").expect("reads");
    assert_eq!(found[0].stdin.as_deref(), Some("CUDA_VISIBLE_DEVICES=0 run\n"));
    assert_eq!(found[1].stdin.as_deref(), Some("python x"));
  }

  #[test]
  fn case_arms_keep_every_body_and_substitution() {
    assert_eq!(
      words("case $(echo value) in (a|b) echo first ;;& c) case $y in x) echo nested ;; esac ;& *) echo last;; esac"),
      [vec!["echo", "value"], vec!["echo", "first"], vec!["echo", "nested"], vec!["echo", "last"]]
    );
    assert!(commands("case $x in a) ;; esac; echo ok)").is_err());
    assert!(commands("echo ok)").is_err());
    assert!(commands("case $x in a) echo ok").is_err());
    assert_eq!(words("echo $(case $x in a) echo ok;; esac)"), [vec!["echo", "ok"], vec!["echo", "\u{2}"]]);
  }

  #[test]
  fn an_unterminated_quote_is_an_error() {
    assert!(commands("echo 'x").unwrap_err().contains("never closed"));
    assert!(commands("echo $(ls").unwrap_err().contains("before `)`"));
  }
}
