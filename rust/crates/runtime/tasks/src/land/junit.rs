//! The failing tests of one JUnit report, as the CI jobs upload them in their `<check>-junit` artifacts.
//!
//! A test is identified the way `dev/check-unit-test-time.mjs` identifies it: by its binary id and its name. nextest
//! writes the binary id in `classname`; a node testcase has no classname and names its test file in `file`.

use anyhow::Context as _;
use roxmltree::Document;

/// One test: its binary id and its name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TestId {
  pub(crate) binary: String,
  pub(crate) name: String,
}

/// The testcases of one JUnit report that carry a `failure` or `error` child, in document order.
pub(crate) fn failing_tests(xml: &str) -> anyhow::Result<Vec<TestId>> {
  let document = Document::parse(xml).context("a JUnit report is not XML")?;
  let mut failing = Vec::new();
  for testcase in document.descendants().filter(|node| node.has_tag_name("testcase")) {
    if !testcase.children().any(|child| child.has_tag_name("failure") || child.has_tag_name("error")) {
      continue;
    }
    let name = testcase.attribute("name").context("a failing testcase has no name")?;
    let binary = testcase
      .attribute("classname")
      .or_else(|| testcase.attribute("file"))
      .with_context(|| format!("failing testcase {name} names neither a classname nor a file"))?;
    failing.push(TestId { binary: binary.to_string(), name: name.to_string() });
  }
  Ok(failing)
}
