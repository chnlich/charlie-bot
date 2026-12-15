//! The failing tests of one JUnit report, as the CI jobs upload them in their `<check>-junit` artifacts.
//!
//! A test is identified the way `dev/check-unit-test-time.mjs` identifies it: by its binary id and its name. nextest
//! writes the binary id in `classname`; a node testcase has no classname and names its test file in `file`. A failure
//! also carries its detail (`failure_key`), so one testcase can name several failures.

use std::collections::BTreeSet;

use anyhow::Context as _;
use roxmltree::{Document, Node};

use super::failure_key::failure_details;

/// One failure of one test: its binary id, its name and its detail.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TestId {
  pub(crate) binary: String,
  pub(crate) name: String,
  pub(crate) detail: String,
}

/// What one job's JUnit reports say about its failures: the failing tests they name, or the time limit of a step that
/// cut a report off, which names no test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum JobFailures {
  /// The failing tests of the job's reports, in document order.
  Tests(Vec<TestId>),
  /// A report that a step's time limit cut off: the note names the step and its limit.
  CutOff(String),
}

impl JobFailures {
  /// The failing tests the job's reports name; `None` when a time limit cut a report off, so the tests are unknown.
  pub(crate) fn named_tests(self) -> Option<Vec<TestId>> {
    match self {
      Self::Tests(tests) => Some(tests),
      Self::CutOff(_) => None,
    }
  }

  /// The note of the time limit that cut a report off, when one did.
  pub(crate) fn cut_off(&self) -> Option<&str> {
    match self {
      Self::Tests(_) => None,
      Self::CutOff(note) => Some(note.as_str()),
    }
  }
}

/// The failures of the testcases of one JUnit report that carry a `failure` or `error` child, in document order.
pub(crate) fn failing_tests(xml: &str) -> anyhow::Result<Vec<TestId>> {
  let document = Document::parse(xml).context("a JUnit report is not XML")?;
  let mut failing = Vec::new();
  for testcase in document.descendants().filter(|node| node.has_tag_name("testcase")) {
    let failures: Vec<Node> =
      testcase.children().filter(|child| child.has_tag_name("failure") || child.has_tag_name("error")).collect();
    if failures.is_empty() {
      continue;
    }
    let name = testcase.attribute("name").context("a failing testcase has no name")?;
    let binary = testcase
      .attribute("classname")
      .or_else(|| testcase.attribute("file"))
      .with_context(|| format!("failing testcase {name} names neither a classname nor a file"))?;
    let mut details = BTreeSet::new();
    for failure in failures {
      let text: String = failure.descendants().filter(Node::is_text).filter_map(|node| node.text()).collect();
      details.extend(failure_details(&text, failure.attribute("message").unwrap_or_default()));
    }
    failing.extend(details.into_iter().map(|detail| TestId {
      binary: binary.to_string(),
      name: name.to_string(),
      detail,
    }));
  }
  Ok(failing)
}
