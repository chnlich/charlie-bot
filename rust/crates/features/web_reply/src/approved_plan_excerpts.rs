//! Deterministic relevance excerpts of approved open plan bodies for the waiting-item judge's model input.
//!
//! The judge's quote check keeps the complete approved text. This module chooses only the text the model reads: a plan
//! the item links or names keeps its whole body and is placed first; every other plan is ranked by exact character
//! shingles shared with the item, and the highest-ranked passages of the positive matches fit one fixed character
//! budget.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use charliebot_core::str_methods::take_chars;

use crate::approved_plans::ApprovedPlan;
use crate::metadata::WaitingItem;

/// The character budget of approved-plan text in one judge input. The whole body of a plan the item links or names is
/// mandatory and takes the budget first; relevance excerpts of the other plans use what remains.
pub const PLAN_INPUT_BUDGET_CHARS: usize = 100_000;
/// The width of the exact character shingles whose overlap ranks a plan passage. Four characters cover both a short
/// host name such as `vert` and a Chinese phrase without a tokenizer.
const SHINGLE_CHARS: usize = 4;
/// The most characters one non-linked plan contributes as an excerpt.
const PLAN_EXCERPT_CHARS: usize = 3_000;
/// The number of a plan's highest-scoring lines whose scores form the plan's rank.
const PLAN_SCORE_LINES: usize = 5;
/// A shorter title is too ambiguous to count as a plan name across every session.
const NAMED_TITLE_CHARS: usize = 8;

/// The model-input text of each plan and the plans the item links or names. In `inputs`, in the order of `plans`,
/// `Some` is the whole body or excerpt the model reads and `None` leaves the plan out of the input. The complete text
/// stays available to the quote check either way.
pub struct PlanInputSelection {
  pub inputs: Vec<Option<Arc<str>>>,
  pub required: HashSet<(String, i64)>,
}

/// Choose each plan's model input. The whole bodies of `required` plans take the budget first and lead the judge
/// input; positive lexical matches share what remains in rank order.
pub fn select(plans: &[ApprovedPlan], item: &WaitingItem, references: &HashSet<(String, i64)>) -> PlanInputSelection {
  let mut selected = vec![None; plans.len()];
  let mut required = references.clone();
  for plan in plans {
    if item_names_plan(item, plan) {
      required.insert((plan.session_id.clone(), plan.plan_id));
    }
  }

  let mut required_indices: Vec<usize> = plans
    .iter()
    .enumerate()
    .filter_map(|(index, plan)| required.contains(&(plan.session_id.clone(), plan.plan_id)).then_some(index))
    .collect();
  required_indices.sort_by(|left, right| compare_plans(&plans[*left], &plans[*right]));
  let mut used_chars = 0usize;
  for index in required_indices {
    used_chars += char_count(&plans[index].text);
    selected[index] = Some(Arc::clone(&plans[index].text));
  }

  let query = query_text(item);
  let query_canonical = canonical_text(&query);
  let query_shingles: HashSet<&str> = Shingles::new(&query_canonical, SHINGLE_CHARS).collect();
  let query_tokens = short_tokens(&query);
  let mut candidates = Vec::new();
  for (index, plan) in plans.iter().enumerate() {
    if required.contains(&(plan.session_id.clone(), plan.plan_id)) {
      continue;
    }
    let hits = line_hits(&plan.text, &query_shingles, &query_tokens);
    let mut scores: Vec<usize> = hits.iter().map(|(_, score)| *score).collect();
    scores.sort_unstable_by(|left, right| right.cmp(left));
    let score = scores.iter().take(PLAN_SCORE_LINES).sum();
    if score > 0 {
      candidates.push(Candidate { index, score, hits });
    }
  }
  candidates
    .sort_by(|left, right| right.score.cmp(&left.score).then(compare_plans(&plans[left.index], &plans[right.index])));

  let mut remaining = PLAN_INPUT_BUDGET_CHARS.saturating_sub(used_chars);
  for candidate in candidates {
    if remaining == 0 {
      break;
    }
    let cap = PLAN_EXCERPT_CHARS.min(remaining);
    let excerpt = excerpt_text(&plans[candidate.index].text, &candidate.hits, cap);
    if excerpt.is_empty() {
      continue;
    }
    remaining -= char_count(&excerpt);
    selected[candidate.index] = Some(Arc::from(excerpt));
  }
  PlanInputSelection { inputs: selected, required }
}

struct Candidate {
  index: usize,
  score: usize,
  hits: Vec<(usize, usize)>,
}

fn compare_plans(left: &ApprovedPlan, right: &ApprovedPlan) -> std::cmp::Ordering {
  left.session_id.cmp(&right.session_id).then(left.plan_id.cmp(&right.plan_id)).then(left.file.cmp(&right.file))
}

/// The item text whose exact shingles rank the plans: the item itself, its context and its link.
fn query_text(item: &WaitingItem) -> String {
  [Some(item.text.as_str()), item.context.as_deref(), item.link.as_deref()]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n")
}

/// Whether the item names the plan without a file link: its exact title, or its session together with its plan id or
/// approved file name. An unqualified generic file name such as `plan_01.html` names no plan across sessions.
fn item_names_plan(item: &WaitingItem, plan: &ApprovedPlan) -> bool {
  let values = [Some(item.text.as_str()), item.context.as_deref(), item.link.as_deref()];
  values.into_iter().flatten().any(|text| {
    (plan.title.chars().count() >= NAMED_TITLE_CHARS && text.contains(&plan.title))
      || (text.contains(&plan.session_id) && names_plan_in_session_text(text, plan))
  })
}

/// Whether `text` names the plan's id or approved file, in a value already known to name the plan's session.
fn names_plan_in_session_text(text: &str, plan: &ApprovedPlan) -> bool {
  if text.contains(&format!("plan {}", plan.plan_id)) {
    return true;
  }
  let path = Path::new(&plan.file);
  let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
    return false;
  };
  text.contains(file_name) || path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| text.contains(stem))
}

/// One plan's positive line hits as `(line index, score)`.
fn line_hits(text: &str, query_shingles: &HashSet<&str>, query_tokens: &HashSet<String>) -> Vec<(usize, usize)> {
  text
    .lines()
    .enumerate()
    .filter_map(|(index, line)| {
      let score = line_score(line, query_shingles, query_tokens);
      (score > 0).then_some((index, score))
    })
    .collect()
}

/// The number of distinct query shingles a line shares, plus weight for a short ASCII token a shingle cannot carry.
fn line_score(line: &str, query_shingles: &HashSet<&str>, query_tokens: &HashSet<String>) -> usize {
  let canonical = canonical_text(line);
  let mut matched = HashSet::new();
  for shingle in Shingles::new(&canonical, SHINGLE_CHARS) {
    if query_shingles.contains(shingle) {
      matched.insert(shingle);
    }
  }
  let token_matches = short_tokens(line).intersection(query_tokens).count();
  matched.len() + token_matches * 2
}

/// The highest-hit lines of `text` within `cap` characters, in document order. Each selected hit tries its two
/// neighbor lines after every hit is placed, so an excerpt keeps the sentence around it when the budget allows.
fn excerpt_text(text: &str, hits: &[(usize, usize)], cap: usize) -> String {
  if cap == 0 {
    return String::new();
  }
  if char_count(text) <= cap {
    return text.to_string();
  }
  let lines: Vec<&str> = text.lines().collect();
  let mut ordered = hits.to_vec();
  ordered.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
  let mut selected = BTreeSet::new();
  let mut used = 0usize;
  for context_pass in [false, true] {
    for &(hit, _) in &ordered {
      let mut indexes = Vec::new();
      if context_pass {
        if hit > 0 {
          indexes.push(hit - 1);
        }
        if hit + 1 < lines.len() {
          indexes.push(hit + 1);
        }
      } else {
        indexes.push(hit);
      }
      for index in indexes {
        if selected.contains(&index) {
          continue;
        }
        let line_chars = char_count(lines[index]);
        let separator = usize::from(!selected.is_empty());
        if used + separator + line_chars <= cap {
          selected.insert(index);
          used += separator + line_chars;
        } else if !context_pass && selected.is_empty() {
          return take_chars(lines[index], cap).to_string();
        }
      }
    }
  }
  selected.into_iter().map(|index| lines[index]).collect::<Vec<_>>().join("\n")
}

/// Text lowercased and reduced to letters and numbers, so exact shingles match across whitespace and punctuation.
fn canonical_text(text: &str) -> String {
  text.chars().flat_map(char::to_lowercase).filter(|ch| ch.is_alphanumeric()).collect()
}

/// The distinct ASCII alphanumeric tokens of two or three characters in `text`. Longer tokens already carry shingles.
fn short_tokens(text: &str) -> HashSet<String> {
  text
    .split(|ch: char| !ch.is_ascii_alphanumeric())
    .filter(|token| matches!(token.chars().count(), 2..=3))
    .map(str::to_lowercase)
    .collect()
}

fn char_count(text: &str) -> usize {
  text.chars().count()
}

/// Fixed-width character windows over a string, by value. A shorter nonempty string is its one window.
struct Shingles<'a> {
  text: &'a str,
  positions: Vec<usize>,
  width: usize,
  next: usize,
}

impl<'a> Shingles<'a> {
  fn new(text: &'a str, width: usize) -> Self {
    let mut positions: Vec<usize> = text.char_indices().map(|(index, _)| index).collect();
    positions.push(text.len());
    Self { text, positions, width, next: 0 }
  }
}

impl<'a> Iterator for Shingles<'a> {
  type Item = &'a str;

  fn next(&mut self) -> Option<Self::Item> {
    if self.text.is_empty() {
      return None;
    }
    if self.positions.len() <= self.width {
      if self.next == 0 {
        self.next = 1;
        return Some(self.text);
      }
      return None;
    }
    if self.next + self.width >= self.positions.len() {
      return None;
    }
    let start = self.positions[self.next];
    let end = self.positions[self.next + self.width];
    self.next += 1;
    Some(&self.text[start..end])
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn plan(session_id: &str, plan_id: i64, title: &str, file: &str, text: &str) -> ApprovedPlan {
    ApprovedPlan {
      session_id: session_id.to_string(),
      plan_id,
      title: title.to_string(),
      file: file.to_string(),
      hosts: Vec::new(),
      text: Arc::from(text),
    }
  }

  fn choose(plans: &[ApprovedPlan], item: &WaitingItem) -> Vec<Option<Arc<str>>> {
    select(plans, item, &HashSet::new()).inputs
  }

  fn item(text: &str) -> WaitingItem {
    WaitingItem {
      text: text.to_string(),
      context: None,
      link: None,
      since: None,
      since_exact: None,
      judged_kind: None,
      judgement_basis: None,
    }
  }

  fn long_plan_text(target: &str) -> String {
    let mut text = "overview\n".to_string();
    for index in 0..80 {
      text.push_str(&format!("unrelated filler passage {index} with separate wording\n"));
    }
    text.push_str(target);
    text
  }

  #[test]
  fn a_plan_named_by_its_title_keeps_its_whole_body() {
    let title = "Surpass kernel upgrade approval";
    let body = "x".repeat(PLAN_EXCERPT_CHARS + 100);
    let plans = [plan("s", 7, title, "artifacts/plan_01_v1.html", &body)];
    let input = choose(&plans, &item(&format!("act under {title}")));
    assert_eq!(input[0].as_deref(), Some(body.as_str()));
  }

  #[test]
  fn a_plan_named_by_its_session_and_file_keeps_its_whole_body() {
    let body = "whole body";
    let plans = [plan("session-1", 7, "P", "artifacts/plan_01_v1.html", body)];
    let input = choose(&plans, &item("session-1 plan_01_v1.html says how"));
    assert_eq!(input[0].as_deref(), Some(body));
  }

  #[test]
  fn a_relevant_plan_contributes_a_bounded_excerpt_around_its_matching_line() {
    let target = "the vert kernel upgrade reboots after approval";
    let body = long_plan_text(target);
    let plans = [plan("session-1", 7, "P", "artifacts/p.html", &body)];
    let input = choose(&plans, &item("restart vert for the kernel upgrade"));
    let excerpt = input[0].as_ref().expect("a positive plan has an excerpt");
    assert!(excerpt.contains(target), "{excerpt}");
    assert!(char_count(excerpt) <= PLAN_EXCERPT_CHARS);
    assert!(!excerpt.contains("unrelated filler passage 60"), "{excerpt}");
  }

  #[test]
  fn a_zero_relevance_plan_is_left_out() {
    let body = "nothing in this plan matches the item's vocabulary";
    let plans = [plan("s", 7, "P", "artifacts/p.html", body)];
    let input = choose(&plans, &item("vert kernel upgrade"));
    assert!(input[0].is_none());
  }

  #[test]
  fn the_selected_excerpts_stay_inside_the_plan_input_budget() {
    let target = "the vert kernel upgrade reboots after approval";
    let body = long_plan_text(target);
    let plans: Vec<_> = (0..60).map(|index| plan(&format!("s{index:03}"), 1, "P", "artifacts/p.html", &body)).collect();
    let input = choose(&plans, &item("restart vert for the kernel upgrade"));
    let total: usize = input.iter().flatten().map(|text| char_count(text)).sum();
    assert!(total <= PLAN_INPUT_BUDGET_CHARS, "the selected input is {total} characters");
    assert!(input.iter().any(Option::is_some));
  }

  #[test]
  fn character_shingles_cover_their_edge_cases() {
    assert_eq!(Shingles::new("", SHINGLE_CHARS).collect::<Vec<_>>(), Vec::<&str>::new());
    assert_eq!(Shingles::new("abc", SHINGLE_CHARS).collect::<Vec<_>>(), vec!["abc"]);
    assert_eq!(Shingles::new("abcd", SHINGLE_CHARS).collect::<Vec<_>>(), vec!["abcd"]);
    assert_eq!(Shingles::new("abcde", SHINGLE_CHARS).collect::<Vec<_>>(), vec!["abcd", "bcde"]);
  }
}
