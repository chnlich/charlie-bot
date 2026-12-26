//! The evidence schema a task close carries.

use serde::{Deserialize, Serialize};

// The prefixes of the entries in `result_refs`. Every writer and reader of an entry uses these consts.

/// Prefix for a run reference in a child report's result_refs.
pub const RUN_REF_PREFIX: &str = "run:";
/// Prefix for the task spec's hash.
pub const SPEC_REF_PREFIX: &str = "spec:";
/// Prefix for a review run reference.
pub const REVIEW_REF_PREFIX: &str = "review:";
/// Prefix for landing evidence, `<branch>@<commit>`.
pub const LANDING_REF_PREFIX: &str = "landed:";

/// The `result_refs` entry that names a run.
pub fn run_ref(run_id: &str) -> String {
  format!("{RUN_REF_PREFIX}{run_id}")
}

/// The `result_refs` entry that names a review run.
pub fn review_ref(run_id: &str) -> String {
  format!("{REVIEW_REF_PREFIX}{run_id}")
}

/// The target branch and commit offered as landing evidence.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LandingEvidence {
  pub branch: String,
  pub commit: String,
  #[serde(default)]
  pub repo_path: Option<String>,
}

/// Evidence supplied for an operator, automatic, or sequence completion.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionEvidence {
  #[serde(default)]
  pub summary: String,
  #[serde(default)]
  pub result_refs: Vec<String>,
  #[serde(default)]
  pub run_ids: Vec<String>,
  #[serde(default)]
  pub review_run_ids: Vec<String>,
  #[serde(default)]
  pub landing: Option<LandingEvidence>,
  /// An own-task archive's statement that the user's message says they are done reading; a session that handed over
  /// a page needs it.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub user_finished: bool,
}

/// The sequence outcome written onto its worker child's close fact and report.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SequenceCloseOutcome {
  Completed,
  Blocked,
  Failed,
  Cancelled,
}

impl SequenceCloseOutcome {
  /// The wire spelling of the outcome. The close fact's `sequence_outcome`, the child report's outcome and the
  /// sequence trait's text carry it. The close fact's `outcome` holds the lifecycle value instead.
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Completed => "completed",
      Self::Blocked => "blocked",
      Self::Failed => "failed",
      Self::Cancelled => "cancelled",
    }
  }
}
