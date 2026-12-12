//! One assertion's result. The struct is a leaf so the assertion modules can build outcomes without importing the
//! dispatcher that runs them.

use serde::Serialize;

/// One assertion's name, whether it passed, and the detail a failure prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssertionOutcome {
  pub name: String,
  pub passed: bool,
  pub detail: String,
}

/// The outcome of the assertion `name`, with the detail a failure prints.
pub(crate) fn outcome(name: &str, passed: bool, detail: impl Into<String>) -> AssertionOutcome {
  AssertionOutcome { name: name.to_owned(), passed, detail: detail.into() }
}
