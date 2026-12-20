//! The hold rounds shared by web and thread replies. One finding on a submission leads to one more read; any other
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
