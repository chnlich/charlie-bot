//! The one-question rule of a `div.fork`. A block holds one question, so its visible option lines sit in one list and
//! it carries one `p.rec`. The fork-options check reports each break of the rule. The plan template's grammar comment
//! and the cold-read prompt state the same rule, so a writer and the check read one definition.

use charliebot_html::dom::{Element, find};

/// Each way the open `div.fork` at `fork` breaks the one-question rule, as the phrase the check reports after the
/// fork's number and section. `option_lines` are the fork's visible option lines, as the check collects them.
pub(crate) fn one_question_breaks(
  nodes: &[Element],
  fork: usize,
  option_lines: &[usize],
) -> Vec<String> {
  let mut breaks = Vec::new();
  let mut list_sizes: Vec<(Option<usize>, usize)> = Vec::new();
  for &line in option_lines {
    let list = nodes[line].parent;
    match list_sizes.iter_mut().find(|(parent, _)| *parent == list) {
      Some((_, size)) => *size += 1,
      None => list_sizes.push((list, 1)),
    }
  }
  if list_sizes.len() > 1 {
    let sizes: Vec<usize> = list_sizes.iter().map(|(_, size)| *size).collect();
    breaks.push(format!(
      "has option lines in {} lists ({} lines); one fork holds one question",
      sizes.len(),
      join_counts(&sizes)
    ));
  }
  let recommendations = find(nodes, fork, "p", &["rec"]).len();
  if recommendations > 1 {
    breaks.push(format!("has {recommendations} p.rec (1 allowed)"));
  }
  breaks
}

/// The counts as a phrase: `3 and 2` for two, `3, 2 and 1` for three.
fn join_counts(counts: &[usize]) -> String {
  match counts.split_last() {
    Some((last, [])) => last.to_string(),
    Some((last, rest)) => {
      let head: Vec<String> = rest.iter().map(usize::to_string).collect();
      format!("{} and {last}", head.join(", "))
    }
    None => String::new(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_html::dom::parse_dom;

  /// The breaks of the first `div.fork` in `source`, counting every `li` in it as an option line.
  fn breaks_of(source: &str) -> Vec<String> {
    let nodes = parse_dom(source).unwrap();
    let fork = find(&nodes, 0, "div", &["fork"])[0];
    let lines = find(&nodes, fork, "li", &[]);
    one_question_breaks(&nodes, fork, &lines)
  }

  #[test]
  fn one_list_and_one_recommendation_break_nothing() {
    let source = "<div class=\"fork\"><p class=\"q\">Which?</p>\
       <ul><li>「keep」: keep it.</li><li>「delete」: delete it.</li></ul>\
       <p class=\"rec\">Recommendation: 「keep」.</p></div>";
    assert!(breaks_of(source).is_empty());
  }

  #[test]
  fn option_lines_in_two_lists_break_the_rule_with_both_counts() {
    let source = "<div class=\"fork\"><p class=\"q\">Which?</p>\
       <ul><li>「keep」: keep it.</li><li>「delete」: delete it.</li><li>「move」: move it.</li></ul>\
       <ul><li>「skip」: skip it.</li><li>「other」: other.</li></ul></div>";
    assert_eq!(
      breaks_of(source),
      ["has option lines in 2 lists (3 and 2 lines); one fork holds one question"]
    );
  }

  #[test]
  fn option_lines_in_three_lists_list_every_count() {
    let source = "<div class=\"fork\"><ul><li>a</li><li>b</li></ul><ul><li>c</li></ul>\
       <ol><li>d</li><li>e</li><li>f</li></ol></div>";
    assert_eq!(
      breaks_of(source),
      ["has option lines in 3 lists (2, 1 and 3 lines); one fork holds one question"]
    );
  }

  #[test]
  fn two_recommendations_break_the_rule() {
    let source = "<div class=\"fork\"><ul><li>「keep」: keep it.</li><li>「delete」: delete it.</li></ul>\
       <p class=\"rec\">Recommendation: 「keep」.</p><p class=\"rec\">Second: 「delete」.</p></div>";
    assert_eq!(breaks_of(source), ["has 2 p.rec (1 allowed)"]);
  }
}
