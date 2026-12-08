//! The numbering of a taste-match spec's open decisions. The spec renders each one under its fork tag: `[F1]` for the
//! first listed question, `[F2]` for the second, and so on. A spec written by hand copies the numbering that the page
//! shows in its `span.fn`, such as `[E]` or `[2]`, so a leading bracketed letter or number is numbering too. The
//! delegation parser strips that numbering from a listed question, and the gate reads an `[F<n>]` tag from a verdict
//! claim. The question text that remains must match the page's question exactly, after whitespace is collapsed.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

static LEADING_TAG: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\[(?:F[1-9][0-9]*|[A-Za-z]|[0-9]+)\]\s+").expect("the leading tag pattern is a valid regex")
});
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[F([0-9]+)\]").expect("the tag pattern is a valid regex"));

/// The tag of the open decision at the 1-based `position` in the spec's list.
pub fn tag(position: usize) -> String {
  format!("[F{position}]")
}

/// The text after the numbering that starts it (`[F<n>]`, or a page ordinal `[E]`, `[2]`), or the whole text when it
/// starts with none.
pub fn strip_leading(text: &str) -> &str {
  LEADING_TAG.find(text).map_or(text, |tag| &text[tag.end()..])
}

/// The distinct tag numbers in `text`, as written: `[F1]` and `[F01]` are different tags.
pub fn numbers_in(text: &str) -> BTreeSet<String> {
  TAG.captures_iter(text).map(|captures| captures[1].to_owned()).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_leading_tag_is_stripped_and_a_tag_elsewhere_is_kept() {
    assert_eq!(strip_leading("[F1] Which store?"), "Which store?");
    assert_eq!(strip_leading("[F12]  长问题"), "长问题");
    assert_eq!(strip_leading("[E] 要不要把 9 次断开发给 Google 问？"), "要不要把 9 次断开发给 Google 问？");
    assert_eq!(strip_leading("[2] Which store?"), "Which store?");
    assert_eq!(strip_leading("[e] Which store?"), "Which store?");
    assert_eq!(strip_leading("[0] Which store?"), "Which store?");
    assert_eq!(strip_leading("Which [F2] store?"), "Which [F2] store?");
    assert_eq!(strip_leading("Which store?"), "Which store?");
  }

  #[test]
  fn a_claim_lists_its_distinct_tag_numbers() {
    assert_eq!(tag(3), "[F3]");
    assert_eq!(numbers_in("[F1] Which [F1] store?"), BTreeSet::from(["1".to_owned()]));
    assert_eq!(numbers_in("[F1] [F2] Which"), BTreeSet::from(["1".to_owned(), "2".to_owned()]));
    assert!(numbers_in("Which store?").is_empty());
  }
}
