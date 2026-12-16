//! The numbering of a taste-match spec's items. An item is an open decision or a settled line. The spec renders each
//! open decision under `[F<n>]` and each settled line under `[S<n>]`, counted within its kind in the page's order. A
//! spec written by hand copies the numbering that the page shows in its `span.fn`, such as `[E]` or `[2]`, so a leading
//! bracketed letter or number is numbering too. The delegation parser strips that numbering from a listed item, and the
//! gate reads an `[F<n>]` or `[S<n>]` tag from a verdict claim. The item text that remains must match the page's text
//! exactly, after whitespace is collapsed.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

static LEADING_TAG: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\[(?:[FS][1-9][0-9]*|[A-Za-z]|[0-9]+)\]\s+")
    .expect("the leading tag pattern is a valid regex")
});
static LEADING_NUMBERED: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\[([FS])[1-9][0-9]*\]\s+")
    .expect("the leading numbered tag pattern is a valid regex")
});
static TAG: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\[([FS])([0-9]+)\]").expect("the tag pattern is a valid regex"));

/// The kind of a numbered item: an open decision (`F`) or a settled line (`S`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
  Open,
  Settled,
}

impl Kind {
  /// The letter of the kind's tag.
  pub fn letter(self) -> char {
    match self {
      Kind::Open => 'F',
      Kind::Settled => 'S',
    }
  }

  fn from_letter(letter: &str) -> Option<Kind> {
    match letter {
      "F" => Some(Kind::Open),
      "S" => Some(Kind::Settled),
      _ => None,
    }
  }
}

/// The tag of the item of `kind` at the 1-based `position` within its kind in the spec's list.
pub fn tag(kind: Kind, position: usize) -> String {
  format!("[{}{position}]", kind.letter())
}

/// The text after the numbering that starts it (`[F<n>]`, `[S<n>]`, or a page ordinal `[E]`, `[2]`), or the whole text
/// when it starts with none.
pub fn strip_leading(text: &str) -> &str {
  LEADING_TAG.find(text).map_or(text, |tag| &text[tag.end()..])
}

/// The kind of the numbering that starts `text`, or `None` when it starts with no `[F<n>]` or `[S<n>]` tag.
pub fn leading_kind(text: &str) -> Option<Kind> {
  LEADING_NUMBERED.captures(text).and_then(|captures| Kind::from_letter(&captures[1]))
}

/// The distinct tags in `text`, as written: `[F1]` and `[F01]` are different tags.
pub fn tags_in(text: &str) -> BTreeSet<(Kind, String)> {
  TAG
    .captures_iter(text)
    .filter_map(|captures| Some((Kind::from_letter(&captures[1])?, captures[2].to_owned())))
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_leading_tag_is_stripped_and_a_tag_elsewhere_is_kept() {
    assert_eq!(strip_leading("[F1] Which store?"), "Which store?");
    assert_eq!(strip_leading("[F12]  长问题"), "长问题");
    assert_eq!(
      strip_leading("[E] 要不要把 9 次断开发给 Google 问？"),
      "要不要把 9 次断开发给 Google 问？"
    );
    assert_eq!(strip_leading("[2] Which store?"), "Which store?");
    assert_eq!(strip_leading("[e] Which store?"), "Which store?");
    assert_eq!(strip_leading("[0] Which store?"), "Which store?");
    assert_eq!(strip_leading("Which [F2] store?"), "Which [F2] store?");
    assert_eq!(strip_leading("Which store?"), "Which store?");
  }

  #[test]
  fn a_claim_lists_its_distinct_tags_of_each_kind() {
    assert_eq!(tag(Kind::Open, 3), "[F3]");
    assert_eq!(tag(Kind::Settled, 1), "[S1]");
    assert_eq!(tags_in("[F1] Which [F1] store?"), BTreeSet::from([(Kind::Open, "1".to_owned())]));
    assert_eq!(
      tags_in("[S1] [F2] Which"),
      BTreeSet::from([(Kind::Open, "2".to_owned()), (Kind::Settled, "1".to_owned())])
    );
    assert!(tags_in("Which store?").is_empty());
  }

  #[test]
  fn the_leading_numbering_names_its_kind() {
    assert_eq!(leading_kind("[S2] Which store?"), Some(Kind::Settled));
    assert_eq!(leading_kind("[F1] Which store?"), Some(Kind::Open));
    assert_eq!(leading_kind("[E] Which store?"), None);
    assert_eq!(strip_leading("[S2] Which store?"), "Which store?");
  }
}
