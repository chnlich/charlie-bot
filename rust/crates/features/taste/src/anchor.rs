//! The anchor field of a verify line: its decision category, then the `T<id>`s that the decision requires the page to
//! cite. A parenthetical note in the anchor is commentary, so the `T<id>`s it names (ruled-out or considered precedents)
//! require nothing of the page. The evidence field carries those notes.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::citation_check;

static EARLIER_ANSWER: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\bA([1-9][0-9]*)\b").expect("the earlier answer pattern is a valid regex")
});

/// The `T<id>`s that an anchor names as required: those outside its parenthetical notes and after its category. An
/// anchor whose text after the category is `none` names none.
pub fn required_ids(anchor: &str) -> BTreeSet<String> {
  let stripped = strip_parentheticals(anchor);
  let after_category = stripped.split_once(';').map_or(stripped.as_str(), |(_, rest)| rest);
  if after_category.trim().eq_ignore_ascii_case("none") {
    return BTreeSet::new();
  }
  citation_check::named_ids(after_category)
}

/// The earlier answers that an anchor names, as their `A<n>` numbers: those outside its parenthetical notes and after
/// its category.
pub fn earlier_answer_numbers(anchor: &str) -> BTreeSet<usize> {
  let stripped = strip_parentheticals(anchor);
  let after_category = stripped.split_once(';').map_or(stripped.as_str(), |(_, rest)| rest);
  EARLIER_ANSWER
    .captures_iter(after_category)
    .filter_map(|captures| captures[1].parse().ok())
    .collect()
}

/// The text without its balanced parenthetical notes, `(...)` and `（...）`, nested ones included. A bracket with no
/// partner stays in the text, so the ids beside it still count.
fn strip_parentheticals(text: &str) -> String {
  let chars: Vec<char> = text.chars().collect();
  let mut removed = vec![false; chars.len()];
  let mut open = Vec::new();
  let indexed_chars = chars.iter().enumerate();
  for (index, ch) in indexed_chars {
    match ch {
      '(' | '（' => open.push(index),
      ')' | '）' => {
        if let Some(start) = open.pop() {
          removed[start..=index].iter_mut().for_each(|flag| *flag = true);
        }
      }
      _ => {}
    }
  }
  chars.iter().zip(removed).filter(|(_, gone)| !gone).map(|(ch, _)| *ch).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn ids(anchor: &str) -> Vec<String> {
    required_ids(anchor).into_iter().collect()
  }

  #[test]
  fn none_after_the_category_names_no_id_even_when_its_notes_name_some() {
    assert!(ids("stays-with-user; none (T1777, T1297 considered)").is_empty());
    assert!(ids("stays-with-user; none（T1777 considered）").is_empty());
  }

  #[test]
  fn ids_outside_the_parentheses_are_required_and_the_notes_are_not() {
    assert_eq!(ids("stays-with-user; T1830 (T1777 considered)"), vec!["1830"]);
  }

  #[test]
  fn nested_and_fullwidth_notes_are_stripped_whole() {
    assert_eq!(ids("stays-with-user; T1830 （看 (T1 (T2) 与 T3) 注）, T4"), vec!["1830", "4"]);
  }

  #[test]
  fn earlier_answers_after_the_category_are_named_by_number() {
    let names = |anchor: &str| earlier_answer_numbers(anchor).into_iter().collect::<Vec<_>>();
    assert_eq!(names("settled-by-taste; A1"), vec![1]);
    assert_eq!(names("stays-with-user; T507, A2 (A3 considered)"), vec![2]);
    assert!(names("settled-by-taste; T507").is_empty());
  }

  #[test]
  fn an_unmatched_bracket_keeps_the_ids_beside_it() {
    assert_eq!(ids("omitted-taste; (T1830"), vec!["1830"]);
    assert_eq!(ids("omitted-taste; T1830) T1652"), vec!["1652", "1830"]);
  }

  #[test]
  fn an_anchor_without_a_category_names_the_ids_it_holds() {
    assert_eq!(ids("T1830 (T1777)"), vec!["1830"]);
  }
}
