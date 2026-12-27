//! How the reader takes a `|` and a `&`: it marks the command that reads a pipe, so a guard can follow a pipeline, and
//! the command that goes to the background, which runs in a subshell.

use super::{Reader, Simple};

impl Reader {
  /// A `|` ends the command and marks the next one as reading this command's stdout. `||` is a list separator like
  /// `;`, so it ends the command without the mark; `|&` pipes stderr too and still marks the next command.
  pub(super) fn pipe(&mut self, word: &mut Option<String>, words: &mut Simple) {
    if self.arms.pattern {
      self.finish_word(word, words);
      self.arms.separated = true;
      return;
    }
    self.end(word, words);
    if self.peek() == Some('|') {
      self.bump();
    } else {
      if self.peek() == Some('&') {
        self.bump();
      }
      self.piped_pending = true;
    }
  }

  /// `&&` joins two commands as `;` does; a single `&` sends the command before it to the background.
  pub(super) fn ampersand(&mut self, word: &mut Option<String>, words: &mut Simple) {
    if self.peek() == Some('&') {
      self.bump();
    } else {
      words.background = !self.arms.pattern;
    }
    self.separate(word, words);
  }
}

#[cfg(test)]
mod tests {
  use crate::commands::shell_lexer::commands;

  fn piped(text: &str) -> Vec<bool> {
    commands(text).expect("reads").iter().map(|command| command.piped).collect()
  }

  #[test]
  fn a_pipe_marks_each_right_side_command_and_list_separators_do_not() {
    assert_eq!(
      piped("cat a | ssh h 'cat > f' || echo no |& wc -l; echo done"),
      [false, true, false, true, false]
    );
  }

  #[test]
  fn a_single_ampersand_marks_the_command_it_ends() {
    let read = commands("a && b & c 2>&1; d &").expect("reads");
    let background: Vec<bool> = read.iter().map(|command| command.background).collect();
    assert_eq!(background, [false, true, false, true]);
  }

  #[test]
  fn a_substitution_does_not_take_the_pending_pipe_mark() {
    assert_eq!(piped("cat a | echo $(date) | wc -l"), [false, false, true, true]);
  }
}
