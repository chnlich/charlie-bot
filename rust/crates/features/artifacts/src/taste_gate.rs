//! The taste gate of an artifact page. It reads the page's open forks, which the taste package reads back through the
//! registry's page-forks reader, and it runs the `taste-cited` assertion through the taste hooks. The citation check
//! and the taste-match dispatch live in `features/taste`, which this crate reaches only through the registry.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context as AnyhowContext;
use charliebot_core::artifact_genre::Genre;
use charliebot_core::str_methods;
use charliebot_services::RuntimeHooks;
use charliebot_services::taste_hooks::{ApproverAnswer, PageForksReader, TasteHooks};

use crate::artifact_check::{self, AssertionOutcome, FORK_RESOLVED_SHAPE, TASTE_CITED};
use crate::fork_resolved::is_resolved;
use crate::fork_resolved_shape;
use charliebot_html::dom::{Child, Element, element_text, find, parse_dom};

/// The normalized question of each open fork of the page at `page`, in page order: the text of its `p.q` without the
/// `span.fn` ordinal, with whitespace collapsed. The open forks come from `artifact_check::open_forks`, whose resolved
/// predicate is the shared one of `fork_resolved.rs`.
pub fn open_fork_questions(page: &Path) -> anyhow::Result<Vec<String>> {
  let source =
    std::fs::read_to_string(page).with_context(|| format!("could not read {}", page.display()))?;
  let nodes = parse_dom(&source)?;
  let questions = artifact_check::open_forks(&nodes)
    .into_iter()
    .map(|(_, fork)| {
      find(&nodes, fork, "p", &["q"])
        .first()
        .map(|&question| question_text(&nodes, question))
        .unwrap_or_default()
    })
    .collect();
  Ok(questions)
}

/// The normalized `span.fn` number of each open fork of the page at `page`, in page order: the text of the first
/// `span.fn` inside the fork's first `p.q`, whitespace collapsed, or `None` for an open fork with no number. The open
/// forks come from `artifact_check::open_forks`, whose resolved predicate is the shared one of `fork_resolved.rs`.
pub fn open_fork_numbers(page: &Path) -> anyhow::Result<Vec<Option<String>>> {
  let nodes = parse_page(page)?;
  let numbers = artifact_check::open_forks(&nodes)
    .into_iter()
    .map(|(_, fork)| fork_number(&nodes, fork))
    .collect();
  Ok(numbers)
}

/// The normalized text of the first `span.fn` inside the fork's first `p.q`, or `None` when it has none.
fn fork_number(nodes: &[Element], fork: usize) -> Option<String> {
  find(nodes, fork, "p", &["q"])
    .first()
    .and_then(|&question| find(nodes, question, "span", &["fn"]).first().copied())
    .map(|number| str_methods::collapse_whitespace(&element_text(nodes, number)))
    .filter(|number| !number.is_empty())
}

/// The number and question of each numbered fork of the page at `page`, resolved or open, in page order.
pub fn numbered_questions(page: &Path) -> anyhow::Result<Vec<(String, String)>> {
  let nodes = parse_page(page)?;
  let questions = find(&nodes, 0, "div", &["fork"])
    .into_iter()
    .filter_map(|fork| {
      let number = fork_number(&nodes, fork)?;
      let question = find(&nodes, fork, "p", &["q"]).first().map(|&q| question_text(&nodes, q))?;
      Some((number, question))
    })
    .collect();
  Ok(questions)
}

/// The text of each line of the page's settled block, in page order, whitespace collapsed.
pub fn settled_lines(page: &Path) -> anyhow::Result<Vec<String>> {
  Ok(fork_resolved_shape::settled_lines(&parse_page(page)?))
}

/// The answers the approver marked on the page's resolved forks, in page order: each resolved fork's question, and the
/// text of its direct `p.resolved` that carries the approver's answer marker.
pub fn approver_answers(page: &Path) -> anyhow::Result<Vec<ApproverAnswer>> {
  let nodes = parse_page(page)?;
  let answers = find(&nodes, 0, "div", &["fork"])
    .into_iter()
    .filter(|&fork| is_resolved(&nodes, fork))
    .filter_map(|fork| {
      let answer = find(&nodes, fork, "p", &["resolved"]).into_iter().find(|&paragraph| {
        nodes[paragraph].parent == Some(fork)
          && nodes[paragraph].attrs.contains_key(fork_resolved_shape::APPROVER_ANSWER)
      })?;
      let question = find(&nodes, fork, "p", &["q"])
        .first()
        .map_or_else(String::new, |&q| question_text(&nodes, q));
      let answer = str_methods::collapse_whitespace(&element_text(&nodes, answer));
      Some(ApproverAnswer { question, answer })
    })
    .collect();
  Ok(answers)
}

fn parse_page(page: &Path) -> anyhow::Result<Vec<Element>> {
  let source =
    std::fs::read_to_string(page).with_context(|| format!("could not read {}", page.display()))?;
  parse_dom(&source)
}

/// The text of a question element, without its ordinal span, whitespace collapsed.
fn question_text(nodes: &[Element], question: usize) -> String {
  let mut text = String::new();
  for child in &nodes[question].children {
    match child {
      Child::Element(element)
        if nodes[*element].tag == "span" && nodes[*element].classes.contains("fn") => {}
      Child::Element(element) => text.push_str(&element_text(nodes, *element)),
      Child::Text(value) => text.push_str(value),
    }
  }
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The taste hooks every assertion run needs, because the `taste-cited` assertion always runs for its genre.
pub(crate) fn wanted_hooks(registry: &RuntimeHooks) -> anyhow::Result<Arc<dyn TasteHooks>> {
  registry.taste_hooks()
}

/// The `taste-cited` outcome of the page, judged by the taste hooks. A sitrep or explain page with no open fork has no
/// decision to cite, so it yields no outcome.
pub(crate) fn taste_cited(
  genre: Genre,
  page: &Path,
  home: &Path,
  hooks: &dyn TasteHooks,
) -> anyhow::Result<Vec<AssertionOutcome>> {
  let source = std::fs::read_to_string(page)
    .with_context(|| format!("could not read artifact {}", page.display()))?;
  if matches!(genre, Genre::Sitrep | Genre::Explain) {
    let nodes = parse_dom(&source)?;
    if artifact_check::open_forks(&nodes).is_empty() {
      return Ok(Vec::new());
    }
  }
  let (passed, detail) = hooks.check_citations(&source, home)?;
  Ok(vec![AssertionOutcome { name: TASTE_CITED.to_owned(), passed, detail }])
}

/// The `fork-resolved-shape` outcomes of the page, judged with the precedent-id scan of the taste hooks. A page that
/// passes yields one passing outcome; each failing block yields one failing outcome that names its question.
pub(crate) fn fork_resolved_shape(
  page: &Path,
  hooks: &dyn TasteHooks,
) -> anyhow::Result<Vec<AssertionOutcome>> {
  let source = std::fs::read_to_string(page)
    .with_context(|| format!("could not read artifact {}", page.display()))?;
  let nodes = parse_dom(&source)?;
  let problems = fork_resolved_shape::problems(&nodes, &|text: &str| hooks.precedent_ids_in(text));
  if problems.is_empty() {
    return Ok(vec![AssertionOutcome {
      name: FORK_RESOLVED_SHAPE.to_owned(),
      passed: true,
      detail: String::new(),
    }]);
  }
  Ok(
    problems
      .into_iter()
      .map(|detail| AssertionOutcome {
        name: FORK_RESOLVED_SHAPE.to_owned(),
        passed: false,
        detail,
      })
      .collect(),
  )
}

/// The name of the outcome that checks each taste id in the page's text for its gloss.
pub(crate) const SHORTHAND_GLOSSED: &str = "shorthand-glossed";

/// The `shorthand-glossed` outcome of the page, judged by the taste hooks. Every genre runs it.
pub(crate) fn shorthand_glossed(
  page: &Path,
  home: &Path,
  hooks: &dyn TasteHooks,
) -> anyhow::Result<Vec<AssertionOutcome>> {
  let refusal = hooks.check_shorthand_page(page, home)?;
  let passed = refusal.is_none();
  let detail = refusal.unwrap_or_else(|| "every taste id is glossed".to_owned());
  Ok(vec![AssertionOutcome { name: SHORTHAND_GLOSSED.to_owned(), passed, detail }])
}

/// The page-forks reader that the registry hands the taste package.
pub struct PageForks;

impl PageForksReader for PageForks {
  fn open_fork_questions(&self, page: &Path) -> anyhow::Result<Vec<String>> {
    open_fork_questions(page)
  }

  fn open_fork_numbers(&self, page: &Path) -> anyhow::Result<Vec<Option<String>>> {
    open_fork_numbers(page)
  }

  fn settled_lines(&self, page: &Path) -> anyhow::Result<Vec<String>> {
    settled_lines(page)
  }

  fn numbered_questions(&self, page: &Path) -> anyhow::Result<Vec<(String, String)>> {
    numbered_questions(page)
  }

  fn approver_answers(&self, page: &Path) -> anyhow::Result<Vec<ApproverAnswer>> {
    approver_answers(page)
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;

  use tempfile::TempDir;

  use super::*;
  use crate::test_support::StubTasteHooks;

  fn write_page(name: &str, body: &str) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory is available");
    let path = dir.path().join(name);
    fs::write(&path, format!("<!DOCTYPE html><html><body>{body}</body></html>"))
      .expect("the page writes");
    (dir, path)
  }

  fn fork(question: &str, class: &str) -> String {
    format!(
      "<div class=\"{class}\"><p class=\"q\"><span class=\"fn\">1.</span>  {question} </p><p class=\"rec\">r</p>\
       <p class=\"trade\">t</p></div>"
    )
  }

  #[test]
  fn a_resolved_fork_without_the_answer_marker_fails_the_shape_outcome_by_name() {
    let body = "<div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">1</span> Which store?</p>\
       <p class=\"resolved\">Resolved: 「keep」, settled by T843.</p></div>";
    let (_dir, page) = write_page("plan_export_v1.html", body);

    let outcomes = fork_resolved_shape(&page, &StubTasteHooks).expect("the check runs");

    assert_eq!(outcomes.len(), 1, "{outcomes:#?}");
    assert_eq!(outcomes[0].name, "fork-resolved-shape");
    assert!(!outcomes[0].passed);
    assert!(outcomes[0].detail.contains("'Which store?'"), "{}", outcomes[0].detail);
  }

  #[test]
  fn a_resolved_fork_with_the_answer_marker_passes_the_shape_outcome() {
    let body = "<div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">1</span> Which store?</p>\
       <p class=\"resolved\" data-approver-answer>Resolved: 「keep」.</p></div>";
    let (_dir, page) = write_page("plan_export_v1.html", body);

    let outcomes = fork_resolved_shape(&page, &StubTasteHooks).expect("the check runs");

    assert_eq!(outcomes.len(), 1, "{outcomes:#?}");
    assert!(outcomes[0].passed, "{outcomes:#?}");
  }

  #[test]
  fn open_forks_are_the_normalized_questions_of_unresolved_blocks() {
    let body = format!(
      "{}{}{}",
      fork("Which   store?", "fork"),
      fork("Settled already?", "fork resolved"),
      fork("Which label?", "fork")
    );
    let (_dir, page) = write_page("plan_export_v1.html", &body);

    let questions = open_fork_questions(&page).expect("the page reads");

    assert_eq!(questions, vec!["Which store?".to_owned(), "Which label?".to_owned()]);
  }

  #[test]
  fn a_fork_with_a_resolved_paragraph_is_not_open() {
    let body = "<div class=\"fork\"><p class=\"resolved\">done</p><p class=\"q\">Which?</p></div>";
    let (_dir, page) = write_page("plan_export_v1.html", body);

    assert!(open_fork_questions(&page).expect("the page reads").is_empty());
  }

  #[test]
  fn a_zero_fork_sitrep_skips_taste_cited_and_an_open_fork_sitrep_runs_it() {
    let hooks = StubTasteHooks;
    let (_dir, bare) = write_page("sitrep_status_v1.html", "<p>No decision.</p>");
    let (_dir2, forked) = write_page("sitrep_status_v2.html", &fork("Which store?", "fork"));
    let home = tempfile::tempdir().expect("a temporary home is available");

    let skipped = taste_cited(Genre::Sitrep, &bare, home.path(), &hooks).expect("the check runs");
    let ran = taste_cited(Genre::Sitrep, &forked, home.path(), &hooks).expect("the check runs");

    assert!(skipped.is_empty());
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].name, TASTE_CITED);
  }

  #[test]
  fn the_shorthand_outcome_fails_a_page_the_hooks_refuse_and_passes_the_rest() {
    let hooks = StubTasteHooks;
    let (dir, bare) = write_page("bare_taste_id.html", "<p>推翻 T978</p>");
    let (_dir2, glossed) =
      write_page("plan_glossed_v1.html", "<p>推翻 T978（10-19：一个代码常量）</p>");

    let failed = shorthand_glossed(&bare, dir.path(), &hooks).expect("the check runs");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, SHORTHAND_GLOSSED);
    assert!(!failed[0].passed);
    assert!(failed[0].detail.contains("shorthand-glossed: T978"), "{}", failed[0].detail);

    let passed = shorthand_glossed(&glossed, dir.path(), &hooks).expect("the check runs");
    assert!(passed[0].passed, "{}", passed[0].detail);
  }

  #[test]
  fn a_plan_page_without_forks_still_runs_taste_cited() {
    let hooks = StubTasteHooks;
    let (_dir, plan) = write_page("plan_export_v1.html", "<p>No decision.</p>");
    let home = tempfile::tempdir().expect("a temporary home is available");

    let ran = taste_cited(Genre::Plan, &plan, home.path(), &hooks).expect("the check runs");

    assert_eq!(ran.len(), 1);
  }

  #[test]
  fn settled_lines_and_approver_answers_read_only_marked_user_and_settled_items() {
    let body = concat!(
      "<div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">1.</span> Where do logs go?</p>",
      "<p class=\"resolved\" data-approver-answer>Resolved: 「stdout」.</p></div>",
      "<div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">2.</span> Unmarked?</p>",
      "<p class=\"resolved\">Resolved: 「no」.</p></div>",
      "<details id=\"settled\"><ul><li>Which store? 「A」, T1（1-1：test）, 「B」</li></ul></details>",
    );
    let (_dir, page) = write_page("plan_export_v1.html", body);

    assert_eq!(
      settled_lines(&page).expect("settled lines read"),
      vec!["Which store? 「A」, T1（1-1：test）, 「B」".to_owned()]
    );
    assert_eq!(
      approver_answers(&page).expect("approver answers read"),
      vec![ApproverAnswer {
        question: "Where do logs go?".to_owned(),
        answer: "Resolved: 「stdout」.".to_owned()
      }]
    );
  }
}
