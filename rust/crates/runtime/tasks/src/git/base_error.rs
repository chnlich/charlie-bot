use std::fmt::{Display, Formatter};

/// Raised when a `--base-branch` value is ambiguous or unresolvable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseBranchResolutionError {
  message: String,
  unanswered: bool,
}

impl BaseBranchResolutionError {
  pub(super) fn new(message: impl Into<String>) -> Self {
    Self { message: message.into(), unanswered: false }
  }

  /// A git read that failed or timed out: the base was not judged.
  pub(super) fn unanswered(message: impl Into<String>) -> Self {
    Self { message: message.into(), unanswered: true }
  }

  /// Whether the error says only that the check could not run, not that the base cannot be used.
  pub(crate) fn is_unanswered(&self) -> bool {
    self.unanswered
  }
}

impl Display for BaseBranchResolutionError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(&self.message)
  }
}

impl std::error::Error for BaseBranchResolutionError {}
