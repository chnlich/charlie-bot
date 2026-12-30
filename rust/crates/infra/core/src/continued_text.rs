//! One answer stored as several `assistant` rows. A row that sets `event_types::CONTINUES_TEXT` goes on with the text
//! of the `assistant` row before it, so a reader of an answer's text joins the two with no separator.

use crate::event_types::{CONTINUES_TEXT, EventFields};
use crate::text_repr::is_truthy;

/// Whether an `assistant` event goes on with the text of the `assistant` row before it.
pub fn continues_text<E: EventFields>(event: &E) -> bool {
  event.field(CONTINUES_TEXT).is_some_and(is_truthy)
}

/// The newest whole text of a walk that reads rows newest first. `T` is what the reader keeps about a text's newest
/// row, such as its timestamp.
pub struct NewestText<T> {
  tail: Option<(String, T)>,
}

impl<T> Default for NewestText<T> {
  fn default() -> Self {
    Self { tail: None }
  }
}

impl<T> NewestText<T> {
  /// Takes the next older row that holds text. Gives the whole text when this row starts it.
  pub fn push_older(&mut self, text: &str, continues: bool, newest: T) -> Option<(String, T)> {
    let (mut whole, newest) = self.tail.take().unwrap_or((String::new(), newest));
    whole.insert_str(0, text);
    if continues {
      self.tail = Some((whole, newest));
      return None;
    }
    Some((whole, newest))
  }

  /// The text of a walk that ended before the row that starts it, such as a history slice that begins between two rows.
  pub fn into_partial(self) -> Option<(String, T)> {
    self.tail
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn continued_rows_join_and_a_cut_walk_keeps_its_text() {
    let mut walk = NewestText::default();
    assert_eq!(walk.push_older(" rest", true, 2), None);
    assert_eq!(walk.push_older("First.", false, 1), Some(("First. rest".to_string(), 2)));
    assert_eq!(walk.push_older(" cut", true, 3), None);
    assert_eq!(walk.into_partial(), Some((" cut".to_string(), 3)));
  }
}
