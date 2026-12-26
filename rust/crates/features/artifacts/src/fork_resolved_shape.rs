//! The `fork-resolved-shape` check: the shape of each resolved `div.fork` and of the page's settled block. A resolved
//! fork keeps only its question (`p.q`) and one direct `p.resolved` that carries the approver's answer, marked
//! `data-approver-answer`. The settled block, `details#settled`, is the closed footer block that holds the questions a
//! precedent settled: it stays closed, sits after the last section, and holds one line per question that cites a
//! `T<id>` precedent and quotes the chosen option in 「」. The precedent ids come from the caller's
//! scan, which the taste package owns, so this module reads markup only.

use std::collections::BTreeSet;

use charliebot_core::{str_methods, text_repr};

use crate::fork_resolved::is_resolved;
use charliebot_html::dom::{Element, element_text, find};
use charliebot_html::fork_options::{DEMO_CLASS, NO_DEMO_CLASS};

/// The attribute that marks a resolved fork's `p.resolved` as the approver's own answer.
pub(crate) const APPROVER_ANSWER: &str = "data-approver-answer";

/// The id of the footer block of precedent-settled questions.
const SETTLED_BLOCK_ID: &str = "settled";

/// The parts a resolved fork may not hold, as (tag, classes): options, demos, the recommendation, the tradeoff, the
/// reason line of a still picture and the folded explainer.
const UNRESOLVED_PARTS: [(&str, &[&str]); 8] = [
  ("ul", &[]),
  ("ol", &[]),
  ("li", &[]),
  ("div", &[DEMO_CLASS]),
  ("p", &["rec"]),
  ("p", &["trade"]),
  ("p", &[NO_DEMO_CLASS]),
  ("details", &[]),
];

/// The `fork-resolved-shape` problems of the page, one per failing block, each naming the question that block asks.
/// `precedent_ids` maps a text to the precedent ids it names. An empty list passes the page.
pub(crate) fn problems(
  nodes: &[Element],
  precedent_ids: &dyn Fn(&str) -> BTreeSet<String>,
) -> Vec<String> {
  let mut problems = resolved_fork_problems(nodes);
  problems.extend(settled_block_problem(nodes, precedent_ids));
  problems
}

fn resolved_fork_problems(nodes: &[Element]) -> Vec<String> {
  let mut problems = Vec::new();
  for (index, fork) in find(nodes, 0, "div", &["fork"]).into_iter().enumerate() {
    if !is_resolved(nodes, fork) {
      continue;
    }
    let mut reasons = Vec::new();
    let held: Vec<String> = UNRESOLVED_PARTS
      .iter()
      .filter(|(tag, classes)| !find(nodes, fork, tag, classes).is_empty())
      .map(|(tag, classes)| part_name(tag, classes))
      .collect();
    if !held.is_empty() {
      reasons
        .push(format!("holds {}; a resolved fork keeps only p.q and p.resolved", held.join(", ")));
    }
    if !answered(nodes, fork) {
      reasons.push(format!(
        "its p.resolved carries no {APPROVER_ANSWER}; a resolved fork records the approver's answer, and a question \
         that a precedent settles is one line of details#settled"
      ));
    }
    if !reasons.is_empty() {
      let question = question_text(nodes, fork);
      problems.push(format!(
        "fork #{} {question} is resolved but {}",
        index + 1,
        reasons.join("; ")
      ));
    }
  }
  problems
}

/// Whether the fork's direct `p.resolved` child carries the approver's answer marker. A `p.resolved` deeper in the
/// fork does not count: the fork-counts check already fails it.
fn answered(nodes: &[Element], fork: usize) -> bool {
  find(nodes, fork, "p", &["resolved"]).into_iter().any(|paragraph| {
    nodes[paragraph].parent == Some(fork) && nodes[paragraph].attrs.contains_key(APPROVER_ANSWER)
  })
}

/// The question of a fork as its reader sees it: the text of its `p.q` without the ordinal span, quoted.
pub(crate) fn question_text(nodes: &[Element], fork: usize) -> String {
  let Some(&question) = find(nodes, fork, "p", &["q"]).first() else {
    return text_repr::str_repr("");
  };
  let mut text = element_text(nodes, question);
  for ordinal in find(nodes, question, "span", &["fn"]) {
    text = text.replacen(&element_text(nodes, ordinal), "", 1);
  }
  text_repr::str_repr(&str_methods::collapse_whitespace(&text))
}

fn part_name(tag: &str, classes: &[&str]) -> String {
  classes.iter().fold(tag.to_owned(), |name, class| format!("{name}.{class}"))
}

/// The one settled-block problem of the page, or `None` when the page has no settled block or the block passes. The
/// reasons join into one line, which starts with the block's name.
fn settled_block_problem(
  nodes: &[Element],
  precedent_ids: &dyn Fn(&str) -> BTreeSet<String>,
) -> Option<String> {
  let blocks = settled_blocks(nodes);
  let &block = blocks.first()?;
  let mut reasons = Vec::new();
  if blocks.len() > 1 {
    reasons.push(format!("holds {} blocks; the page holds one", blocks.len()));
  }
  if nodes[block].attrs.contains_key("open") {
    reasons.push("is open by default; it stays closed".to_owned());
  }
  if let Some(section) = find(nodes, 0, "section", &[]).into_iter().find(|&section| section > block)
  {
    reasons
      .push(format!("sits before section {}", text_repr::str_repr(&section_title(nodes, section))));
  }
  for (line, item) in find(nodes, block, "li", &[]).into_iter().enumerate() {
    let text = str_methods::collapse_whitespace(&element_text(nodes, item));
    let question = text.split_once('「').map_or(text.as_str(), |(question, _)| question);
    let question = question.trim().trim_end_matches('→').trim();
    if precedent_ids(&text).is_empty() {
      reasons.push(format!("line {} {} cites no T<id>", line + 1, text_repr::str_repr(question)));
    }
    if quote_count(&text) == 0 {
      reasons.push(format!(
        "line {} {} holds no 「」 quote",
        line + 1,
        text_repr::str_repr(question)
      ));
    }
  }
  (!reasons.is_empty()).then(|| format!("details#settled {}", reasons.join("; ")))
}

/// The settled blocks of the page, in page order: each `details` element whose id is the settled block's.
fn settled_blocks(nodes: &[Element]) -> Vec<usize> {
  find(nodes, 0, "details", &[])
    .into_iter()
    .filter(|&block| {
      nodes[block].attrs.get("id").and_then(Option::as_deref) == Some(SETTLED_BLOCK_ID)
    })
    .collect()
}

/// The collapsed text of each line of the page's settled block, in page order. The block is the page's first settled
/// block; a page with none has no lines.
pub(crate) fn settled_lines(nodes: &[Element]) -> Vec<String> {
  let Some(&block) = settled_blocks(nodes).first() else {
    return Vec::new();
  };
  find(nodes, block, "li", &[])
    .into_iter()
    .map(|item| str_methods::collapse_whitespace(&element_text(nodes, item)))
    .collect()
}

/// The collapsed text of a section's first h2, or `<unnamed section>` when the section has none.
fn section_title(nodes: &[Element], section: usize) -> String {
  match find(nodes, section, "h2", &[]).first() {
    Some(&heading) => str_methods::collapse_whitespace(&element_text(nodes, heading)),
    None => "<unnamed section>".to_owned(),
  }
}

/// The number of 「」 quotes that hold text in `text`. An empty pair does not count.
fn quote_count(text: &str) -> usize {
  text
    .split('「')
    .skip(1)
    .filter(|quoted| quoted.split_once('」').is_some_and(|(inside, _)| !inside.is_empty()))
    .count()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::precedent_ids;
  use charliebot_html::dom::parse_dom;

  /// The problems of a page whose body is `body`, with the artifacts tests' precedent scan.
  fn problems_of(body: &str) -> Vec<String> {
    let nodes = parse_dom(&format!("<html><body>{body}</body></html>")).unwrap();
    problems(&nodes, &|text: &str| precedent_ids(text))
  }

  const SECTION_5: &str = r#"<section><h2><span class="n">5</span> Trade-offs</h2>"#;
  const SECTION_6_AND_SETTLED: &str = r#"<section><h2><span class="n">6</span> Other Details</h2></section>
    <details class="details-layer" id="settled"><summary>Settled 1 item</summary><ul>
      <li>Which option? → 「keep」. Based on T843.</li>
    </ul></details>"#;

  #[test]
  fn a_resolved_fork_with_the_answer_marker_passes_even_when_it_cites_a_precedent() {
    let page = format!(
      r#"{SECTION_5}<div class="fork resolved"><p class="q"><span class="fn">1</span> Which option?</p>
        <p class="resolved" data-approver-answer>Resolved: 「keep」, as the approver chose; T843 is background.</p></div></section>"#
    );
    assert_eq!(problems_of(&page), Vec::<String>::new());
  }

  #[test]
  fn a_resolved_fork_without_the_answer_marker_fails_and_names_its_question() {
    let page = format!(
      r#"{SECTION_5}<div class="fork resolved"><p class="q"><span class="fn">2</span> Which option?</p>
        <p class="resolved">Resolved: 「keep」, settled by T843 and T334.</p></div></section>"#
    );
    let failures = problems_of(&page);
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(
      failures[0].starts_with("fork #1 'Which option?' is resolved but its p.resolved carries no"),
      "{failures:#?}"
    );
    assert!(failures[0].contains("data-approver-answer"), "{failures:#?}");
  }

  #[test]
  fn a_resolved_fork_that_keeps_options_demos_recommendation_tradeoff_or_explainer_fails_and_lists_each()
   {
    let page = format!(
      r#"{SECTION_5}<div class="fork resolved"><p class="q"><span class="fn">3</span> Which option?</p>
        <ul><li>「keep」: keep it.</li></ul><div class="demo"><span class="who">Sample</span></div>
        <p class="rec">Recommendation: 「keep」.</p><p class="trade">Tradeoff.</p>
        <details class="details-layer"><summary>More</summary><p>More.</p></details>
        <p class="resolved" data-approver-answer>Resolved: 「keep」.</p></div></section>"#
    );
    let failures = problems_of(&page);
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(
      failures[0]
        .contains("holds ul, li, div.demo, p.rec, p.trade, details; a resolved fork keeps only p.q and p.resolved"),
      "{failures:#?}"
    );
  }

  #[test]
  fn a_page_without_resolved_forks_or_a_settled_block_passes() {
    let page = format!(
      r#"{SECTION_5}<div class="fork"><p class="q"><span class="fn">1</span> Open?</p>
        <p class="rec">Recommendation.</p><p class="trade">Tradeoff.</p></div></section>"#
    );
    assert_eq!(problems_of(&page), Vec::<String>::new());
  }

  #[test]
  fn a_closed_settled_block_after_the_last_section_passes_when_each_line_cites_and_quotes() {
    let page = format!("{SECTION_5}</section>{SECTION_6_AND_SETTLED}");
    assert_eq!(problems_of(&page), Vec::<String>::new());
  }

  #[test]
  fn an_open_settled_block_fails() {
    let page = format!(
      "{SECTION_5}</section>{}",
      SECTION_6_AND_SETTLED.replace(r#"id="settled""#, r#"id="settled" open"#)
    );
    let failures = problems_of(&page);
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(failures[0].contains("is open by default; it stays closed"), "{failures:#?}");
  }

  #[test]
  fn a_settled_block_before_a_section_fails_and_names_that_section() {
    let page = format!(
      r#"{SECTION_5}<div class="fork"><p class="q">Open?</p></div></section>
      <details class="details-layer" id="settled"><summary>Settled</summary><ul>
        <li>Which? → 「keep」. T843.</li></ul></details>
      <section><h2><span class="n">6</span> Other Details</h2></section>"#
    );
    let failures = problems_of(&page);
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(failures[0].contains("sits before section '6 Other Details'"), "{failures:#?}");
  }

  #[test]
  fn two_settled_blocks_fail() {
    let block = r#"<details class="details-layer" id="settled"><summary>Settled</summary><ul>
        <li>Which? → 「keep」. T843.</li></ul></details>"#;
    let failures = problems_of(&format!("{SECTION_5}</section>{block}{block}"));
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(failures[0].contains("holds 2 blocks; the page holds one"), "{failures:#?}");
  }

  #[test]
  fn a_settled_line_without_a_precedent_id_fails_and_names_its_question() {
    let page = format!(
      r#"{SECTION_5}</section><details class="details-layer" id="settled"><summary>Settled</summary><ul>
        <li>Which? → 「keep」.</li></ul></details>"#
    );
    let failures = problems_of(&page);
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(failures[0].contains("line 1 'Which?' cites no T<id>"), "{failures:#?}");
  }

  #[test]
  fn a_settled_line_without_an_undo_reply_passes() {
    let page = format!(
      r#"{SECTION_5}</section><details class="details-layer" id="settled"><summary>Settled</summary><ul>
        <li>Which store? → 「A」. T843 settles it.</li></ul></details>"#
    );
    assert_eq!(problems_of(&page), Vec::<String>::new());
  }

  #[test]
  fn a_settled_line_without_a_quote_fails_and_names_its_question() {
    let page = format!(
      r#"{SECTION_5}</section><details class="details-layer" id="settled"><summary>Settled</summary><ul>
        <li>Which store is kept? T843 settles it.</li></ul></details>"#
    );
    let failures = problems_of(&page);
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(
      failures[0].contains("line 1 'Which store is kept? T843 settles it.' holds no 「」 quote"),
      "{failures:#?}"
    );
  }
}
