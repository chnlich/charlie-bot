//! The simple commands of a readback's `sh -c` script, split the way `sh` splits its words, for the load-time rules.
//!
//! The load check sees a readback only as its script spells it. This module splits the script into simple commands: each
//! with its leading `NAME=value` assignments and its words, redirections dropped. A command substitution is split as a
//! script of its own. Nothing is expanded, so `$HOME` stays text. A script this reader cannot split is an error, and the
//! caller refuses it. The sandbox's exec gate judges every exec again at run time.

/// One simple command: its leading `NAME=value` assignments and its words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimpleCommand {
  pub assignments: Vec<(String, String)>,
  pub words: Vec<String>,
}

/// The reserved words that open or close a compound command. They separate commands when they start one, so
/// `do KUBECONFIG=… cmd` reads as the command `KUBECONFIG=… cmd`.
const COMPOUND_WORDS: [&str; 9] = ["do", "done", "then", "else", "elif", "fi", "{", "}", "!"];

/// `commands`: every simple command of `script` in order. A command substitution's commands come before the command that
/// holds it. An error names the part that cannot be read.
pub fn commands(script: &str) -> Result<Vec<SimpleCommand>, String> {
  let chars: Vec<char> = script.chars().collect();
  let mut reader =
    Reader { chars: &chars, at: 0, done: Vec::new(), current: SimpleCommand::default() };
  reader.run()?;
  Ok(reader.done)
}

/// A word as the reader read it. `quoted` is set when any part of it was quoted or escaped, so a quoted reserved word is
/// an argument. `stopped_by_redirect` is set when a `<` or `>` ended it, which makes a bare digit run a file descriptor.
struct Word {
  text: String,
  quoted: bool,
  stopped_by_redirect: bool,
}

struct Reader<'a> {
  chars: &'a [char],
  at: usize,
  done: Vec<SimpleCommand>,
  current: SimpleCommand,
}

impl Reader<'_> {
  fn peek(&self, offset: usize) -> Option<char> {
    self.chars.get(self.at + offset).copied()
  }

  fn run(&mut self) -> Result<(), String> {
    while let Some(c) = self.peek(0) {
      match c {
        ' ' | '\t' => self.at += 1,
        '\n' | ';' | '(' | ')' => {
          self.at += 1;
          self.finish();
        }
        '&' if self.peek(1) == Some('&') => {
          self.at += 2;
          self.finish();
        }
        '&' if self.peek(1) == Some('>') => self.redirect()?,
        '&' => {
          self.at += 1;
          self.finish();
        }
        '|' => {
          self.at += if self.peek(1) == Some('|') { 2 } else { 1 };
          self.finish();
        }
        '<' | '>' => self.redirect()?,
        '#' => {
          while self.peek(0).is_some_and(|next| next != '\n') {
            self.at += 1;
          }
        }
        _ => {
          let word = self.word()?;
          // A bare digit run before a redirection is the descriptor the redirection names, not an argument.
          let descriptor = word.stopped_by_redirect && !word.quoted && is_descriptor(&word.text);
          if !descriptor {
            self.push(word);
          }
        }
      }
    }
    self.finish();
    Ok(())
  }

  /// A redirection operator and its target, which is dropped.
  fn redirect(&mut self) -> Result<(), String> {
    if self.peek(0) == Some('&') {
      self.at += 1;
    }
    if self.peek(0) == Some('<') && matches!(self.peek(1), Some('(' | '<')) {
      return Err("process substitution and here-documents are not read".to_string());
    }
    while matches!(self.peek(0), Some('<' | '>' | '&' | '|')) {
      self.at += 1;
    }
    while matches!(self.peek(0), Some(' ' | '\t')) {
      self.at += 1;
    }
    if self.peek(0).is_some_and(|next| !is_separator(next)) {
      self.word()?;
    }
    Ok(())
  }

  /// One word, with its quotes removed and its command substitutions split into `done`.
  fn word(&mut self) -> Result<Word, String> {
    let mut text = String::new();
    let mut quoted = false;
    while let Some(c) = self.peek(0) {
      if is_separator(c) || c == '<' || c == '>' {
        break;
      }
      match c {
        '\'' => {
          quoted = true;
          self.at += 1;
          loop {
            match self.peek(0) {
              None => return Err("an unterminated single quote".to_string()),
              Some('\'') => {
                self.at += 1;
                break;
              }
              Some(inside) => {
                text.push(inside);
                self.at += 1;
              }
            }
          }
        }
        '"' => {
          quoted = true;
          self.at += 1;
          self.double_quoted(&mut text)?;
        }
        '\\' => {
          quoted = true;
          self.at += 1;
          match self.peek(0) {
            None => return Err("a trailing backslash".to_string()),
            Some('\n') => self.at += 1,
            Some(escaped) => {
              text.push(escaped);
              self.at += 1;
            }
          }
        }
        '$' if self.peek(1) == Some('(') => {
          self.at += 2;
          let inner = self.until_close_paren()?;
          text.push_str(&format!("$({inner})"));
          self.substitute(&inner)?;
        }
        '`' => {
          self.at += 1;
          let inner = self.until_backtick()?;
          text.push_str(&inner);
          self.substitute(&inner)?;
        }
        _ => {
          text.push(c);
          self.at += 1;
        }
      }
    }
    let stopped_by_redirect = matches!(self.peek(0), Some('<' | '>'));
    Ok(Word { text, quoted, stopped_by_redirect })
  }

  /// The inside of a double-quoted part, with the escapes the shell reads there.
  fn double_quoted(&mut self, text: &mut String) -> Result<(), String> {
    loop {
      match self.peek(0) {
        None => return Err("an unterminated double quote".to_string()),
        Some('"') => {
          self.at += 1;
          return Ok(());
        }
        Some('\\') if matches!(self.peek(1), Some('$' | '`' | '"' | '\\' | '\n')) => {
          if let Some(escaped) = self.peek(1).filter(|escaped| *escaped != '\n') {
            text.push(escaped);
          }
          self.at += 2;
        }
        Some('$') if self.peek(1) == Some('(') => {
          self.at += 2;
          let inner = self.until_close_paren()?;
          text.push_str(&format!("$({inner})"));
          self.substitute(&inner)?;
        }
        Some('`') => {
          self.at += 1;
          let inner = self.until_backtick()?;
          text.push_str(&inner);
          self.substitute(&inner)?;
        }
        Some(c) => {
          text.push(c);
          self.at += 1;
        }
      }
    }
  }

  /// The text up to the parenthesis that closes a `$(`, past that parenthesis. Quotes inside it are skipped whole.
  fn until_close_paren(&mut self) -> Result<String, String> {
    let start = self.at;
    let mut depth = 1usize;
    while let Some(c) = self.peek(0) {
      match c {
        '\'' | '"' => {
          self.at += 1;
          while self.peek(0).is_some_and(|inside| inside != c) {
            self.at += 1;
          }
          if self.peek(0).is_none() {
            return Err("an unterminated quote in a command substitution".to_string());
          }
        }
        '(' => depth += 1,
        ')' => {
          depth -= 1;
          if depth == 0 {
            let inner: String = self.chars[start..self.at].iter().collect();
            self.at += 1;
            return Ok(inner);
          }
        }
        _ => {}
      }
      self.at += 1;
    }
    Err("a command substitution with no closing parenthesis".to_string())
  }

  /// The text up to the next backtick, past it.
  fn until_backtick(&mut self) -> Result<String, String> {
    let mut inner = String::new();
    while let Some(c) = self.peek(0) {
      self.at += 1;
      match c {
        '`' => return Ok(inner),
        '\\' if self.peek(0) == Some('`') => {
          inner.push('`');
          self.at += 1;
        }
        _ => inner.push(c),
      }
    }
    Err("a backtick command substitution with no closing backtick".to_string())
  }

  /// The commands of a command substitution, split before the command that holds it.
  fn substitute(&mut self, inner: &str) -> Result<(), String> {
    let nested = commands(inner)?;
    self.done.extend(nested);
    Ok(())
  }

  fn push(&mut self, word: Word) {
    let at_command_start = self.current.assignments.is_empty() && self.current.words.is_empty();
    if at_command_start && !word.quoted && COMPOUND_WORDS.contains(&word.text.as_str()) {
      self.finish();
      return;
    }
    if self.current.words.is_empty()
      && !word.quoted
      && let Some(assignment) = assignment_of(&word.text)
    {
      self.current.assignments.push(assignment);
      return;
    }
    self.current.words.push(word.text);
  }

  fn finish(&mut self) {
    let command = std::mem::take(&mut self.current);
    if !command.assignments.is_empty() || !command.words.is_empty() {
      self.done.push(command);
    }
  }
}

/// Whether a character ends a word.
fn is_separator(c: char) -> bool {
  matches!(c, ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')')
}

/// Whether a word is a file descriptor number: one or more ASCII digits.
fn is_descriptor(text: &str) -> bool {
  !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `NAME=value` for a word whose name is a shell name, or `None`.
fn assignment_of(text: &str) -> Option<(String, String)> {
  let (name, value) = text.split_once('=')?;
  let mut bytes = name.bytes();
  let first_ok = bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_');
  (first_ok && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then(|| (name.to_string(), value.to_string()))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn words(script: &str) -> Vec<Vec<String>> {
    commands(script).expect("the script splits").into_iter().map(|command| command.words).collect()
  }

  #[test]
  fn sequences_pipes_and_redirections_split_into_simple_commands() {
    assert_eq!(
      words("echo a >/dev/null 2>&1 || { echo b; exit 1; }; kubectl auth whoami | tee x"),
      vec![
        vec!["echo", "a"],
        vec!["echo", "b"],
        vec!["exit", "1"],
        vec!["kubectl", "auth", "whoami"],
        vec!["tee", "x"],
      ]
    );
  }

  #[test]
  fn leading_assignments_are_kept_apart_from_the_words() {
    let parsed =
      commands("KUBECONFIG=/a:/b timeout 20 kubectl get pods").expect("the script splits");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].assignments, vec![("KUBECONFIG".to_string(), "/a:/b".to_string())]);
    assert_eq!(parsed[0].words, vec!["timeout", "20", "kubectl", "get", "pods"]);
  }

  #[test]
  fn quotes_are_removed_and_expansions_stay_text() {
    assert_eq!(
      words(r#"env -u DATABRICKS_TOKEN "/opt/x/$e-okta.yaml" 'a b' c\ d"#),
      vec![vec!["env", "-u", "DATABRICKS_TOKEN", "/opt/x/$e-okta.yaml", "a b", "c d"]]
    );
  }

  #[test]
  fn a_loop_and_a_group_split_into_their_commands() {
    assert_eq!(
      words("for e in mgmt xinjiang; do KUBECONFIG=k timeout 20 kubectl auth whoami; done"),
      vec![
        vec!["for", "e", "in", "mgmt", "xinjiang"],
        vec!["timeout", "20", "kubectl", "auth", "whoami"]
      ]
    );
  }

  #[test]
  fn command_substitutions_are_split_before_their_holder() {
    assert_eq!(
      words("echo $(ssh -T host true)"),
      vec![vec!["ssh", "-T", "host", "true"], vec!["echo", "$(ssh -T host true)"]]
    );
    assert_eq!(
      words("echo `aws sso login`"),
      vec![vec!["aws", "sso", "login"], vec!["echo", "aws sso login"]]
    );
  }

  #[test]
  fn a_script_that_cannot_be_split_is_an_error() {
    assert!(commands("echo 'open").is_err());
    assert!(commands("echo \"open").is_err());
    assert!(commands("echo $(open").is_err());
    assert!(commands("cat <<EOF").is_err());
  }
}
