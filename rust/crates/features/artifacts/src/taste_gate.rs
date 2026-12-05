//! The taste gate of an artifact page. It reads the page's open forks, which the taste package reads back through the
//! registry's page-forks reader, and it runs the `taste-cited` assertion through the taste hooks. The citation check
//! and the taste-match dispatch live in `features/taste`, which this crate reaches only through the registry.

use std::path::Path;
use std::sync::Arc;

use anyhow::Context as AnyhowContext;
use charliebot_registry::Registry;
use charliebot_registry::taste_hooks::{PageForksReader, TasteHooks};

use crate::artifact_check::{self, AssertionOutcome, Child, Element, Genre, TASTE_CITED};

/// Whether the fork at `fork` is open: neither its `resolved` class nor a `p.resolved` child settles it.
pub(crate) fn fork_is_open(nodes: &[Element], fork: usize) -> bool {
  !nodes[fork].classes.contains("resolved") && artifact_check::find(nodes, fork, "p", &["resolved"]).is_empty()
}

/// The normalized question of each open fork of the page at `page`, in page order: the text of its `p.q` without the
/// `span.fn` ordinal, with whitespace collapsed.
pub fn open_fork_questions(page: &Path) -> anyhow::Result<Vec<String>> {
  let source = std::fs::read_to_string(page).with_context(|| format!("could not read {}", page.display()))?;
  let nodes = artifact_check::parse_dom(&source)?;
  let questions = artifact_check::open_forks(&nodes)
    .into_iter()
    .map(|(_, fork)| {
      artifact_check::find(&nodes, fork, "p", &["q"])
        .first()
        .map(|&question| question_text(&nodes, question))
        .unwrap_or_default()
    })
    .collect();
  Ok(questions)
}

/// The text of a question element, without its ordinal span, whitespace collapsed.
fn question_text(nodes: &[Element], question: usize) -> String {
  let mut text = String::new();
  for child in &nodes[question].children {
    match child {
      Child::Element(element) if nodes[*element].tag == "span" && nodes[*element].classes.contains("fn") => {}
      Child::Element(element) => text.push_str(&artifact_check::element_text(nodes, *element)),
      Child::Text(value) => text.push_str(value),
    }
  }
  text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The taste hooks every assertion run needs, because the `taste-cited` assertion always runs for its genre.
pub(crate) fn wanted_hooks(registry: &Registry) -> anyhow::Result<Arc<dyn TasteHooks>> {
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
  let source = std::fs::read_to_string(page).with_context(|| format!("could not read artifact {}", page.display()))?;
  if matches!(genre, Genre::Sitrep | Genre::Explain) {
    let nodes = artifact_check::parse_dom(&source)?;
    if artifact_check::open_forks(&nodes).is_empty() {
      return Ok(Vec::new());
    }
  }
  let (passed, detail) = hooks.check_citations(&source, home)?;
  Ok(vec![AssertionOutcome { name: TASTE_CITED.to_owned(), passed, detail }])
}

/// The page-forks reader that the registry hands the taste package.
pub struct PageForks;

impl PageForksReader for PageForks {
  fn open_fork_questions(&self, page: &Path) -> anyhow::Result<Vec<String>> {
    open_fork_questions(page)
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;

  use super::*;
  use crate::test_support::StubTasteHooks;

  fn write_page(name: &str, body: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory is available");
    let path = dir.path().join(name);
    fs::write(&path, format!("<!DOCTYPE html><html><body>{body}</body></html>")).expect("the page writes");
    (dir, path)
  }

  fn fork(question: &str, class: &str) -> String {
    format!(
      "<div class=\"{class}\"><p class=\"q\"><span class=\"fn\">1.</span>  {question} </p><p class=\"rec\">r</p>\
       <p class=\"trade\">t</p></div>"
    )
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
  fn a_plan_page_without_forks_still_runs_taste_cited() {
    let hooks = StubTasteHooks;
    let (_dir, plan) = write_page("plan_export_v1.html", "<p>No decision.</p>");
    let home = tempfile::tempdir().expect("a temporary home is available");

    let ran = taste_cited(Genre::Plan, &plan, home.path(), &hooks).expect("the check runs");

    assert_eq!(ran.len(), 1);
  }
}
