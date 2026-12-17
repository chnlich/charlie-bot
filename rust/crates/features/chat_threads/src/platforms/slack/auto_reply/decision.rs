//! What one pipeline run decides: the class, the reply that goes out, the sources the reply relies on, and why no
//! answer went out.

use std::time::Duration;

use serde::{Serialize, Serializer};

/// The class of a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
  Answer,
  NeedsOperator,
  Sensitive,
  NoReply,
  External,
}

/// Why the pipeline sent no answer of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
  External,
  /// The conversation's sharing is unknown, so it counts as external.
  ExternalUnknown,
  Sensitive,
  NoReply,
  NeedsOperator,
  CheckFailed,
}

/// The kind of a source the writer may read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
  Conversation,
  SlackSearch,
  GithubCode,
  GithubPull,
  GithubIssue,
  /// A Slurm job's status, from a host the job source reads.
  JobStatus,
  /// The readable log lines of a Slurm job, from a host the job source reads.
  JobLog,
}

impl SourceKind {
  /// The name the material list shows for this kind.
  pub fn label(self) -> &'static str {
    match self {
      SourceKind::Conversation => "conversation",
      SourceKind::SlackSearch => "slack_search",
      SourceKind::GithubCode => "github_code",
      SourceKind::GithubPull => "github_pull",
      SourceKind::GithubIssue => "github_issue",
      SourceKind::JobStatus => "job_status",
      SourceKind::JobLog => "job_log",
    }
  }
}

/// A source the reply relies on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Source {
  pub kind: SourceKind,
  pub link: Option<String>,
}

/// The decision of one pipeline run.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Decision {
  pub kind: Kind,
  /// The reply text with the AI mark, or None when no reply goes out.
  pub reply: Option<String>,
  pub sources: Vec<Source>,
  pub skip_reason: Option<SkipReason>,
  /// True when the burst needs a job's status or log and the job source gave none, so the burst went to the operator.
  pub job_info_missing: bool,
  /// The kinds of sources that had material newer than the as-of time. Their material was left out.
  pub newer_source_kinds: Vec<SourceKind>,
  #[serde(rename = "elapsed_ms", serialize_with = "as_millis")]
  pub elapsed: Duration,
}

impl Decision {
  /// A decision that sends no reply, with no source read.
  pub fn silent(kind: Kind, reason: SkipReason, elapsed: Duration) -> Decision {
    Decision {
      kind,
      reply: None,
      sources: Vec::new(),
      skip_reason: Some(reason),
      job_info_missing: false,
      newer_source_kinds: Vec::new(),
      elapsed,
    }
  }
}

fn as_millis<S: Serializer>(elapsed: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
  serializer.serialize_u128(elapsed.as_millis())
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use super::{Decision, Kind, SkipReason};

  #[test]
  fn a_silent_decision_carries_a_skip_reason_and_no_reply() {
    let decision =
      Decision::silent(Kind::Sensitive, SkipReason::Sensitive, Duration::from_millis(5));
    assert!(decision.reply.is_none());
    assert_eq!(decision.skip_reason, Some(SkipReason::Sensitive));
  }
}
