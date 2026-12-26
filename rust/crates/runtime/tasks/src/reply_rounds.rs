//! The hold rounds shared by web and thread replies. Findings on the first submission allow a second check; any other
//! history posts with the findings of its held submissions recorded.

/// One recorded submission of a reply: its findings.
pub struct CheckRecord {
  pub findings: Vec<String>,
}

/// What the next submission does: read in round `round`, or post with `findings` recorded.
#[derive(Debug, PartialEq)]
pub enum Round {
  Read { round: usize },
  Post { findings: Vec<String> },
}

/// The round of the next submission, from the reply's recorded submissions in log order.
pub fn round_of(records: &[CheckRecord]) -> Round {
  match records {
    [] => Round::Read { round: 1 },
    [only] if !only.findings.is_empty() => Round::Read { round: 2 },
    _ => Round::Post { findings: recorded_findings(records) },
  }
}

/// The distinct findings of a reply's recorded submissions, in log order.
pub fn recorded_findings(records: &[CheckRecord]) -> Vec<String> {
  let mut findings = Vec::new();
  for record in records {
    for finding in &record.findings {
      if !findings.contains(finding) {
        findings.push(finding.clone());
      }
    }
  }
  findings
}

/// The finding that a submission records when its read gave no verdict. `reason` is the read's true reason: it did not
/// answer in time, no reader could start, or its answers were off-form. The submission counts as a round like any held
/// one, so a reader or configuration fault cannot keep a reply from its third submission; the third submission posts
/// with this finding printed and recorded. The text names an earlier read, because a later submission may read the reply
/// cleanly and still post with this finding recorded.
pub fn unanswered_finding(reason: &str) -> String {
  format!("An earlier cold read of this reply {reason}.")
}

/// The backend that an unanswered read records in place of an answering backend's name.
pub const UNANSWERED_READ_BACKEND: &str = "none";
