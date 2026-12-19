//! The resolved-fork contract. A `div.fork` block is resolved when it carries the `resolved` class or holds a
//! `p.resolved`. The genre templates style a block by the same rule (`.fork.resolved, .fork:has(> p.resolved)`), so a
//! block with the class needs its `p.resolved` child, and a `p.resolved` must be the block's direct child. Then the
//! styling, the open-fork checks and the counts read one set of markup. `web/features/artifacts/static/fork-counts.js`
//! applies the same rule in the browser.

use charliebot_html::dom::{Child, Element, find};

/// Whether the `div.fork` at `fork` is resolved: it carries the `resolved` class or holds a `p.resolved` inside it.
pub(crate) fn is_resolved(nodes: &[Element], fork: usize) -> bool {
  nodes[fork].classes.contains("resolved") || !find(nodes, fork, "p", &["resolved"]).is_empty()
}

/// The open and resolved counts of the page's `div.fork` blocks, as `(open, resolved)`. Every block counts, the
/// numbered ones of open and resolved decisions alike. A block whose class and paragraph disagree, or whose
/// `p.resolved` is not a direct child, fails the page with each such problem, so a count never rests on markup
/// that the styling reads differently.
pub(crate) fn fork_counts(nodes: &[Element]) -> Result<(usize, usize), String> {
  let forks = find(nodes, 0, "div", &["fork"]);
  let numbered_forks = forks.iter().enumerate();
  let mut problems = Vec::new();
  let mut resolved = 0;
  for (index, &fork) in numbered_forks {
    let number = index + 1;
    let direct = direct_resolved_paragraphs(nodes, fork);
    if nodes[fork].classes.contains("resolved") && direct == 0 {
      problems.push(format!("fork #{number} has class resolved but no p.resolved child"));
    }
    if find(nodes, fork, "p", &["resolved"]).len() > direct {
      problems.push(format!("fork #{number} holds a p.resolved that is not its direct child"));
    }
    if is_resolved(nodes, fork) {
      resolved += 1;
    }
  }
  if problems.is_empty() {
    Ok((forks.len() - resolved, resolved))
  } else {
    Err(problems.join("; "))
  }
}

fn direct_resolved_paragraphs(nodes: &[Element], fork: usize) -> usize {
  nodes[fork]
    .children
    .iter()
    .filter(|child| match child {
      Child::Element(paragraph) => {
        nodes[*paragraph].tag == "p" && nodes[*paragraph].classes.contains("resolved")
      }
      Child::Text(_) => false,
    })
    .count()
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_html::dom::parse_dom;

  fn page_nodes(html: &str) -> Vec<Element> {
    parse_dom(html).unwrap()
  }

  #[test]
  fn open_and_resolved_forks_count_apart() {
    let nodes = page_nodes(
      r#"<div class="fork"><p class="q">a</p></div><div class="fork resolved"><p class="q">b</p><p class="resolved">Resolved: x.</p></div><div class="fork"><p class="q">c</p><p class="resolved">Resolved: y.</p></div>"#,
    );
    assert_eq!(fork_counts(&nodes), Ok((1, 2)));
  }

  #[test]
  fn a_resolved_class_without_its_paragraph_fails() {
    let nodes = page_nodes(r#"<div class="fork resolved"><p class="q">a</p></div>"#);
    assert_eq!(
      fork_counts(&nodes),
      Err("fork #1 has class resolved but no p.resolved child".to_owned())
    );
  }

  #[test]
  fn a_resolved_paragraph_below_a_direct_child_fails() {
    let nodes = page_nodes(
      r#"<div class="fork"><p class="q">a</p><details class="details-layer"><p class="resolved">Resolved: z.</p></details></div>"#,
    );
    assert_eq!(
      fork_counts(&nodes),
      Err("fork #1 holds a p.resolved that is not its direct child".to_owned())
    );
  }
}
