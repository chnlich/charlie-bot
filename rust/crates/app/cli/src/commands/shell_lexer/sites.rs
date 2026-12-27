//! How the reader records each expansion of the word it builds.

use super::expansion::expansion_starts;
use super::{Reader, push};

impl Reader {
  /// Records that an expansion starts where `word` now ends.
  pub(super) fn mark_site(&mut self, word: &Option<String>) {
    self.marks.sites.push(word.as_ref().map_or(0, String::len));
  }

  /// An unquoted `$` that starts an expansion.
  pub(super) fn push_expansion(&mut self, word: &mut Option<String>) {
    self.mark_site(word);
    push(word, '$');
  }

  /// A double-quoted `$`, which is an expansion before a name or a parameter and text otherwise.
  pub(super) fn mark_variable(&mut self, word: &Option<String>) {
    if expansion_starts('$', self.peek()) {
      self.marks.expanded = true;
      self.mark_site(word);
    }
  }
}
