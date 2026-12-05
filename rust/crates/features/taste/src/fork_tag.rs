//! The fork tag of a taste-match spec's open decision: `[F1]` for the first listed question, `[F2]` for the second, and
//! so on. The spec renders each tag, the delegation parser strips a tag from a listed question, and the gate reads a
//! tag from a verdict claim, so all three share this one format.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

static LEADING_TAG: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"^\[F[1-9][0-9]*\]\s+").expect("the leading tag pattern is a valid regex"));
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[F([0-9]+)\]").expect("the tag pattern is a valid regex"));

/// The tag of the open decision at the 1-based `position` in the spec's list.
pub fn tag(position: usize) -> String {
  format!("[F{position}]")
}

/// The text after the tag that starts it, or the whole text when it starts with no tag.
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
