//! The hold rounds shared by web and thread replies. Findings on the first submission allow a second check; any other
//! history posts with the findings of its held submissions recorded.

use charliebot_store::CompactValue;

/// What the next submission does: read in round `round`, or post with `findings` recorded.
#[derive(Debug, PartialEq)]
pub enum Round {
  Read { round: usize },
  Post { findings: Vec<String> },
}

/// The findings that a recorded submission's event holds.
pub fn event_findings(event: &CompactValue) -> Vec<String> {
  let findings = event.get("findings").and_then(CompactValue::as_array).unwrap_or_default();
  findings.iter().filter_map(CompactValue::as_str).map(str::to_string).collect()
}

/// The round of the next submission, from the findings of each recorded submission in log order.
pub fn round_of(records: &[Vec<String>]) -> Round {
  match records {
    [] => Round::Read { round: 1 },
    [only] if !only.is_empty() => Round::Read { round: 2 },
    _ => Round::Post { findings: recorded_findings(records) },
  }
}

/// The distinct findings of a reply's recorded submissions, in log order.
pub fn recorded_findings(records: &[Vec<String>]) -> Vec<String> {
  let mut findings = Vec::new();
  for finding in records.iter().flatten() {
    if !findings.contains(finding) {
      findings.push(finding.clone());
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
