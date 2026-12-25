use charliebot_html::dom::{Child, Element, find};

use crate::assertion_outcome::{AssertionOutcome, outcome};
use crate::tracking_issue::inside_fold;

pub(crate) const NAME: &str = "user-view";

pub(crate) fn check(nodes: &[Element]) -> Vec<AssertionOutcome> {
  // Older wrapped pages predate the walkthrough and keep their original sharing contract.
  if !nodes.iter().any(|node| node.tag == "html" && node.attrs.contains_key("data-user-view")) {
    return vec![];
  }
  let tables = find(nodes, 0, "table", &[NAME]);
  let reasons = find(nodes, 0, "p", &["no-user-view"]);
  let valid = match (tables.as_slice(), reasons.as_slice()) {
    ([table], []) => !inside_fold(nodes, *table) && complete_table(nodes, *table),
    ([], [reason]) => !inside_fold(nodes, *reason) && has_content(nodes, *reason),
    _ => false,
  };
  let detail = if valid {
    ""
  } else {
    "Show where users get stuck and how the design helps. Outside folds, add one table.user-view \
     with at least one data row and four filled cells per row (who, when, difficulty, response), \
     or one p.no-user-view explaining why nobody sees or uses the result."
  };
  vec![outcome(NAME, valid, detail)]
}

fn has_content(nodes: &[Element], index: usize) -> bool {
  let node = &nodes[index];
  !node.classes.contains("lb")
    && node.children.iter().any(|child| match child {
      Child::Text(text) => !text.trim().is_empty(),
      Child::Element(child) => has_content(nodes, *child),
    })
}

fn complete_table(nodes: &[Element], table: usize) -> bool {
  let mut data = false;
  let mut spans = [0usize; 4];
  for row in find(nodes, table, "tr", &[]) {
    let header = nodes[row].parent.is_some_and(|parent| nodes[parent].tag == "thead");
    let mut available = spans.iter_mut().filter(|span| **span == 0);
    for child in &nodes[row].children {
      let Child::Element(cell) = *child else { continue };
      let node = &nodes[cell];
      if !matches!(node.tag.as_str(), "td" | "th") {
        continue;
      }
      if !has_content(nodes, cell) || node.attrs.contains_key("colspan") {
        return false;
      }
      let Some(slot) = available.next() else { return false };
      *slot = match node.attrs.get("rowspan") {
        None => 1,
        Some(value) => value.as_deref().and_then(|n| n.parse().ok()).unwrap_or(0),
      };
      data |= !header && node.tag == "td";
    }
    if spans.contains(&0) {
      return false;
    }
    spans = spans.map(|span| span - 1);
  }
  data && spans == [0; 4]
}
