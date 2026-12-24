//! Finds the heredoc whose body runs a backtick: its delimiter has no quoting and its body holds an unescaped one.

use super::{BacktickHeredoc, Bodies, Command, Heredoc, Reader};

/// The first `BacktickHeredoc` of `text` and the commands that were read. A text that does not lex still yields what
/// came before the error: an unpaired backtick in a heredoc body is such an error, and its heredoc is still named.
pub fn backtick_heredoc(text: &str) -> (Option<BacktickHeredoc>, Vec<Command>) {
  let mut reader = Reader::new(text, 1, Bodies::Data);
  // The error is dropped on purpose: see above.
  let _ = reader.read_list(None);
  (reader.backtick_heredoc, reader.done.into_iter().map(|(_, command)| command).collect())
}

impl Reader {
  /// Keeps `heredoc` when it is the first one whose `body` runs a backtick. The caller calls this before it reads the
  /// body, so that a body that does not lex is still named.
  pub(super) fn note_backtick_heredoc(&mut self, heredoc: &Heredoc, body: &str) {
    if heredoc.expands && self.backtick_heredoc.is_none() && has_unescaped_backtick(body) {
      self.backtick_heredoc = Some(BacktickHeredoc {
        delimiter: heredoc.delimiter.clone(),
        strips_tabs: heredoc.strips_tabs,
      });
    }
  }
}

fn has_unescaped_backtick(text: &str) -> bool {
  let mut characters = text.chars();
  while let Some(character) = characters.next() {
    match character {
      '\\' => {
        characters.next();
      }
      '`' => return true,
      _ => {}
    }
  }
  false
}
