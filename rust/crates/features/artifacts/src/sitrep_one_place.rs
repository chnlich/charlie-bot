//! The sitrep page's one-place assertion: a run of words that two of its slots share states one fact in two places.
//! The slots are the blocks that carry a status, a decision, a KPI, a table row or a chart track. A link's label and a
//! reference marker are skipped, so a fact named once and linked from another slot passes. The check reads text only,
//! so a page in any language is judged on its words.

use std::collections::{BTreeMap, BTreeSet};

use charliebot_core::{str_methods, text_repr};
use charliebot_html::dom::{Child, Element};

use crate::assertion_outcome::{AssertionOutcome, outcome};

/// The assertion that no run of text shared by two slots of a sitrep page states one fact in both.
pub(crate) const ONE_PLACE: &str = "sitrep-one-place";

/// The fewest tokens in a shared run that the check reports: a shorter run is a common phrase, not a repeated fact.
const MIN_RUN_TOKENS: usize = 6;
/// The classes that mark a slot: a status, a decision, a KPI card, a chart track or a fork.
const SLOT_CLASSES: [&str; 6] = ["sub", "answer", "bottom", "kpi", "track", "fork"];
/// The most characters of a slot's text that a failure names in its label.
const LABEL_CHARS: usize = 24;

/// One slot of the page: its label names the selector and the start of its text.
struct Slot {
  label: String,
  tokens: Vec<String>,
}

/// No run of `MIN_RUN_TOKENS` or more tokens is shared by two slots: each fact sits in one slot.
pub(crate) fn check_one_place(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let slots = slots(nodes);
  let tokens = slots.iter().map(|slot| slot.tokens.as_slice()).collect::<Vec<_>>();
  // Each repeated text, keyed by its display form, with the indexes of every slot that holds it.
  let mut repeats: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
  for (first, second) in candidate_pairs(&tokens) {
    for run in shared_runs(tokens[first], tokens[second]) {
      let members = repeats.entry(display(run)).or_default();
      members.insert(first);
      members.insert(second);
    }
  }
  let failures = repeats
    .iter()
    .map(|(text, members)| {
      let names = members.iter().map(|&slot| slots[slot].label.as_str()).collect::<Vec<_>>().join(", ");
      outcome(
        ONE_PLACE,
        false,
        format!("the text {} repeats across slots {names}; state it in one slot", text_repr::str_repr(text)),
      )
    })
    .collect::<Vec<_>>();
  if failures.is_empty() { vec![outcome(ONE_PLACE, true, "no text repeats across the slots")] } else { failures }
}

/// The top-level slots of the page in document order: a slot nested in another slot belongs to that slot's text.
fn slots(nodes: &[Element]) -> Vec<Slot> {
  (0..nodes.len())
    .filter_map(|index| {
      let selector = slot_selector(nodes, index)?;
      if has_slot_ancestor(nodes, index) {
        return None;
      }
      let text = str_methods::collapse_whitespace(&slot_text(nodes, index));
      let start = text.chars().take(LABEL_CHARS).collect::<String>();
      Some(Slot { label: format!("{selector} {}", text_repr::str_repr(&start)), tokens: tokens(&text) })
    })
    .collect()
}

/// The selector of a slot element, or `None` for an element that is not a slot.
fn slot_selector(nodes: &[Element], index: usize) -> Option<String> {
  let node = &nodes[index];
  if node.tag == "h1" {
    return Some("h1".to_owned());
  }
  if node.tag == "tr" {
    let in_head = node.parent.is_some_and(|parent| nodes[parent].tag == "thead");
    return (!in_head).then(|| "tr".to_owned());
  }
  SLOT_CLASSES.iter().find(|class| node.classes.contains(**class)).map(|class| format!("{}.{class}", node.tag))
}

/// Whether an ancestor of `index` is itself a slot.
fn has_slot_ancestor(nodes: &[Element], index: usize) -> bool {
  let mut ancestor = nodes[index].parent;
  while let Some(parent) = ancestor {
    if slot_selector(nodes, parent).is_some() {
      return true;
    }
    ancestor = nodes[parent].parent;
  }
  false
}

/// The text of an element and its descendants, leaving out links and reference markers.
fn slot_text(nodes: &[Element], element: usize) -> String {
  fn append(nodes: &[Element], element: usize, text: &mut String) {
    for child in &nodes[element].children {
      match child {
        Child::Element(child) if !is_reference(&nodes[*child]) => {
          text.push(' ');
          append(nodes, *child, text);
          text.push(' ');
        }
        Child::Element(_) => {}
        Child::Text(value) => text.push_str(value),
      }
    }
  }
  let mut text = String::new();
  append(nodes, element, &mut text);
  text
}

/// A link, or a `dl` or `dl-local` marker: a reference to a source, not a statement of the page's own.
fn is_reference(node: &Element) -> bool {
  node.tag == "a" || node.classes.contains("dl") || node.classes.contains("dl-local")
}

/// The words of `text`, lowercased: each run of ASCII letters and digits is one token, and each other alphanumeric
/// character, such as a CJK ideograph, is one token. Every other character separates tokens and is not one.
fn tokens(text: &str) -> Vec<String> {
  let mut tokens = Vec::new();
  let mut word = String::new();
  for c in text.chars() {
    if c.is_ascii_alphanumeric() {
      word.push(c.to_ascii_lowercase());
      continue;
    }
    if !word.is_empty() {
      tokens.push(std::mem::take(&mut word));
    }
    if !c.is_ascii() && c.is_alphanumeric() {
      tokens.push(c.to_string());
    }
  }
  if !word.is_empty() {
    tokens.push(word);
  }
  tokens
}

/// Every pair of slots that share a run of `MIN_RUN_TOKENS` tokens, found through an index of the runs.
fn candidate_pairs(slots: &[&[String]]) -> BTreeSet<(usize, usize)> {
  let mut index: BTreeMap<&[String], BTreeSet<usize>> = BTreeMap::new();
  for (slot, &tokens) in slots.iter().enumerate() {
    for window in tokens.windows(MIN_RUN_TOKENS) {
      index.entry(window).or_default().insert(slot);
    }
  }
  let mut pairs = BTreeSet::new();
  for holders in index.values() {
    let holders = holders.iter().copied().collect::<Vec<_>>();
    for (position, &first) in holders.iter().enumerate() {
      for &second in &holders[position + 1..] {
        pairs.insert((first, second));
      }
    }
  }
  pairs
}

/// The maximal runs of `MIN_RUN_TOKENS` or more tokens that `first` and `second` share, each as a slice of `first`.
fn shared_runs<'a>(first: &'a [String], second: &[String]) -> Vec<&'a [String]> {
  let mut runs = Vec::new();
  for i in 0..first.len() {
    for j in 0..second.len() {
      if first[i] != second[j] || (i > 0 && j > 0 && first[i - 1] == second[j - 1]) {
        continue;
      }
      let length =
        (0..).take_while(|&k| i + k < first.len() && j + k < second.len() && first[i + k] == second[j + k]).count();
      if length >= MIN_RUN_TOKENS {
        runs.push(&first[i..i + length]);
      }
    }
  }
  runs
}

/// The display form of a run: ASCII words are separated by spaces, and CJK characters join their neighbours.
fn display(run: &[String]) -> String {
  let mut text = String::new();
  for (index, token) in run.iter().enumerate() {
    if index > 0 && token.is_ascii() && run[index - 1].is_ascii() {
      text.push(' ');
    }
    text.push_str(token);
  }
  text
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_html::dom::parse_dom;

  fn run(body: &str) -> Vec<AssertionOutcome> {
    check_one_place(&parse_dom(&format!("<html><body>{body}</body></html>")).unwrap())
  }

  fn failures(outcomes: &[AssertionOutcome]) -> Vec<String> {
    outcomes.iter().filter(|outcome| !outcome.passed).map(|outcome| outcome.detail.clone()).collect()
  }

  #[test]
  fn one_sentence_in_two_slots_fails_and_names_both_slots() {
    let body = r#"<main><p class="sub">The batched loader is merged on the main branch today.</p>
      <div class="bottom">The batched loader is merged on the main branch today.</div></main>"#;
    let found = failures(&run(body));
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("p.sub"), "{found:?}");
    assert!(found[0].contains("div.bottom"), "{found:?}");
  }

  #[test]
  fn a_status_repeated_in_a_table_row_and_an_answer_fails() {
    let body = r#"<main><div class="answer"><ol><li>Approve a cleanup of the scratch area.</li></ol></div>
      <table><thead><tr><th>Item</th></tr></thead><tbody>
      <tr><td>Approve a cleanup of the scratch area.</td></tr></tbody></table></main>"#;
    assert_eq!(failures(&run(body)).len(), 1);
  }

  #[test]
  fn a_fact_named_once_and_linked_from_another_slot_passes() {
    let body = r#"<main><p class="sub">Read <a href="https://example.com/r">the batched loader is merged on the main branch</a> today.</p>
      <div class="bottom">See the batched loader report for its merge status.</div></main>"#;
    assert!(failures(&run(body)).is_empty());
  }

  #[test]
  fn a_short_phrase_shared_by_two_slots_passes() {
    let body = r#"<main><p class="sub">Open decisions are listed.</p><div class="bottom">Open decisions are listed.</div></main>"#;
    assert!(failures(&run(body)).is_empty());
  }

  #[test]
  fn a_repeated_cjk_sentence_fails() {
    let body = r#"<main><p class="sub">两处分歧已按推荐定下，等你确认。</p><div class="bottom">两处分歧已按推荐定下</div></main>"#;
    let found = failures(&run(body));
    assert_eq!(found.len(), 1);
    assert!(found[0].contains("两处分歧已按推荐定下"), "{found:?}");
  }

  #[test]
  fn a_repeat_inside_one_slot_does_not_fail() {
    let body = r#"<main><div class="answer">The batched loader is merged on the main branch. The batched loader is merged on the main branch.</div></main>"#;
    assert!(failures(&run(body)).is_empty());
  }
}
