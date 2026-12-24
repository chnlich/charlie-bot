//! `draft-card`: the form of a waiting page that carries a draft card. A draft link stands as a card (the class), the
//! card is visible at open, and the page holds no second copy of the message beside it.

use charliebot_html::dom::{Element, find, folded_ancestor};
use charliebot_html::draft_card::{DRAFT_CARD_CLASS, draft_cards, parse_draft_link};

use crate::assertion_outcome::{AssertionOutcome, outcome};

const NAME: &str = "draft-card";
/// The elements whose direct content is "beside" a card.
const CONTAINERS: [&str; 3] = ["section", "main", "body"];
/// The class of the requester's verbatim words, which are not a copy of a message.
const ASKED_CLASS: &str = "asked";

pub(crate) fn check(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let mut failures = Vec::new();
  for link in find(nodes, 0, "a", &[]) {
    let names_draft =
      nodes[link].attrs.get("href").and_then(Option::as_deref).and_then(parse_draft_link).is_some();
    if names_draft && !nodes[link].classes.contains(DRAFT_CARD_CLASS) {
      failures.push("a draft link lacks class=\"draft-card\", so the page shows no card");
    }
  }
  for (card, _) in draft_cards(nodes) {
    if folded_ancestor(nodes, card, None) {
      failures.push("a draft card sits inside a fold: move its link out of the details element");
    }
    let mut container = card;
    while let Some(parent) = nodes[container].parent {
      container = parent;
      if CONTAINERS.contains(&nodes[container].tag.as_str()) {
        break;
      }
    }
    if find(nodes, container, "blockquote", &[])
      .into_iter()
      .any(|quote| !nodes[quote].classes.contains(ASKED_CLASS))
    {
      failures.push(
        "a blockquote stands beside a draft card: the card shows the message, so remove the copy",
      );
    }
  }
  if failures.is_empty() {
    return vec![outcome(NAME, true, "")];
  }
  failures.into_iter().map(|detail| outcome(NAME, false, detail)).collect()
}

#[cfg(test)]
mod tests {
  use charliebot_html::dom::parse_dom;

  use super::*;

  const CARD: &str = r#"<p><a class="draft-card" href="/?session=s#draft-d">card</a></p>"#;

  fn failures(body: &str) -> usize {
    let page = format!("<html><body><main>{body}</main></body></html>");
    check(&parse_dom(&page).unwrap()).iter().filter(|outcome| !outcome.passed).count()
  }

  #[test]
  fn a_card_outside_folds_without_a_copy_passes() {
    assert_eq!(failures(CARD), 0);
    assert_eq!(failures(&format!(r#"<blockquote class="asked">why</blockquote>{CARD}"#)), 0);
  }

  #[test]
  fn each_wrong_form_fails() {
    assert_eq!(failures(r#"<p><a href="/?session=s#draft-d">card</a></p>"#), 1);
    assert_eq!(failures(&format!("<details><summary>s</summary>{CARD}</details>")), 1);
    assert_eq!(failures(&format!("{CARD}<blockquote data-nolabel>the message</blockquote>")), 1);
  }
}
