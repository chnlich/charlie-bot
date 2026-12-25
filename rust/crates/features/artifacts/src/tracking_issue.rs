//! The `tracking-issue` assertion of an understanding page. The page answers which tracking issue its work line uses in
//! one `p.tracking-issue` paragraph outside every fold. The paragraph names the existing issue to reuse, or the place
//! where a new issue is created, or it states that host rules require none. The check reads the paragraph's presence,
//! its position and its emptiness; the tracker itself is named in host rules, not here.

use crate::assertion_outcome::AssertionOutcome;
use charliebot_html::dom::{Element, element_text, find};

/// The assertion name that `artifact check --genre understanding` prints for this check.
pub(crate) const TRACKING_ISSUE: &str = "tracking-issue";

/// The class of the one paragraph that answers the tracking question.
const PARAGRAPH_CLASS: &str = "tracking-issue";

/// Checks that the page carries exactly one non-empty `p.tracking-issue` paragraph outside every fold.
pub(crate) fn check(nodes: &[Element]) -> Vec<AssertionOutcome> {
  let paragraphs = find(nodes, 0, "p", &[PARAGRAPH_CLASS]);
  let paragraph = match paragraphs.as_slice() {
    [] => return vec![fail("missing p.tracking-issue")],
    [paragraph] => *paragraph,
    [_, _, ..] => {
      return vec![fail(format!("more than one p.tracking-issue (found {})", paragraphs.len()))];
    }
  };
  if inside_fold(nodes, paragraph) {
    return vec![fail("p.tracking-issue is inside a fold")];
  }
  if element_text(nodes, paragraph).trim().is_empty() {
    return vec![fail("p.tracking-issue is empty")];
  }
  vec![AssertionOutcome { name: TRACKING_ISSUE.to_owned(), passed: true, detail: String::new() }]
}

fn fail(detail: impl Into<String>) -> AssertionOutcome {
  AssertionOutcome { name: TRACKING_ISSUE.to_owned(), passed: false, detail: detail.into() }
}

/// Whether `element` sits inside a `details` fold.
pub(crate) fn inside_fold(nodes: &[Element], element: usize) -> bool {
  let mut ancestor = nodes[element].parent;
  while let Some(index) = ancestor {
    if nodes[index].tag == "details" {
      return true;
    }
    ancestor = nodes[index].parent;
  }
  false
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::Path;

  use charliebot_user_text_checks::UserTextChecksConfig;

  use super::*;
  use charliebot_core::artifact_genre::Genre;

  use crate::artifact_check::run_assertions_sync_with_user_text;
  use crate::headless_render::RendererSlot;
  use charliebot_html::dom::parse_dom;

  fn outcomes(source: &str) -> Vec<AssertionOutcome> {
    check(&parse_dom(source).unwrap())
  }

  /// Runs only the `tracking-issue` assertion of the understanding genre on `source`, as `artifact check` does.
  fn run_on_page(source: &str) -> Vec<AssertionOutcome> {
    let directory = tempfile::tempdir().unwrap();
    let page = directory.path().join("understanding_tracking_v1.html");
    fs::write(&page, source).unwrap();
    run_assertions_sync_with_user_text(
      Genre::Understanding,
      &page,
      "",
      &RendererSlot::new(),
      None,
      &UserTextChecksConfig::default(),
      Path::new(""),
      Some(vec![TRACKING_ISSUE.to_owned()]),
    )
    .unwrap()
  }

  const WITHOUT_PARAGRAPH: &str = "<section><p>Goal: one sentence.</p></section>";
  const WITH_ISSUE: &str =
    "<section><p class=\"tracking-issue\">Reuse the existing issue.</p></section>";

  #[test]
  fn refuses_a_page_without_the_tracking_issue_paragraph() {
    let result = outcomes(WITHOUT_PARAGRAPH);
    assert_eq!(result.len(), 1);
    assert!(!result[0].passed);
    assert_eq!(result[0].detail, "missing p.tracking-issue");
  }

  #[test]
  fn passes_a_page_whose_paragraph_names_the_issue() {
    assert_eq!(
      outcomes(WITH_ISSUE),
      vec![AssertionOutcome {
        name: TRACKING_ISSUE.to_owned(),
        passed: true,
        detail: String::new()
      }]
    );
  }

  #[test]
  fn refuses_an_empty_paragraph() {
    let result = outcomes("<html><body><p class=\"tracking-issue\">  </p></body></html>");
    assert!(!result[0].passed);
    assert_eq!(result[0].detail, "p.tracking-issue is empty");
  }

  #[test]
  fn refuses_a_paragraph_inside_a_fold() {
    let result = outcomes(
      "<details><summary>Fold</summary><p class=\"tracking-issue\">Reuse the issue.</p></details>",
    );
    assert!(!result[0].passed);
    assert_eq!(result[0].detail, "p.tracking-issue is inside a fold");
  }

  #[test]
  fn refuses_two_paragraphs() {
    let result = outcomes(
      "<p class=\"tracking-issue\">Reuse the first issue.</p><p class=\"tracking-issue\">Reuse another.</p>",
    );
    assert!(!result[0].passed);
    assert_eq!(result[0].detail, "more than one p.tracking-issue (found 2)");
  }

  #[test]
  fn the_understanding_genre_refuses_a_page_without_the_paragraph() {
    let result = run_on_page(WITHOUT_PARAGRAPH);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].name, TRACKING_ISSUE);
    assert!(!result[0].passed);
  }

  #[test]
  fn the_understanding_genre_passes_a_page_whose_paragraph_names_the_issue() {
    assert_eq!(
      run_on_page(WITH_ISSUE),
      vec![AssertionOutcome {
        name: TRACKING_ISSUE.to_owned(),
        passed: true,
        detail: String::new()
      }]
    );
  }
}
