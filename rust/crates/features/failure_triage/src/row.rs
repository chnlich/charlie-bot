//! One collected signature, as every source fills it.

use crate::signature::NoCauseShape;

/// The number of examples one signature keeps.
pub(crate) const EXAMPLE_LIMIT: usize = 5;

/// Where a signature came from.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Source {
  Run,
  Log,
  Call,
  Blocker,
  Job,
}

impl Source {
  /// The row's source text.
  pub fn as_str(self) -> &'static str {
    match self {
      Source::Run => "run",
      Source::Log => "log",
      Source::Call => "call",
      Source::Blocker => "blocker",
      Source::Job => "job",
    }
  }
}

/// One signature with its count, its examples and the material the judge reads.
#[derive(Clone, Debug)]
pub struct CollectedSignature {
  pub signature: String,
  pub source: Source,
  /// The run kind, or `log` for a server-log line.
  pub kind: String,
  /// The normalized cause line that retrieval searches with. Empty for a no-cause record.
  pub cause_line: String,
  /// The no-cause shape, when the record has no cause to judge.
  pub no_cause: Option<NoCauseShape>,
  pub count: usize,
  pub examples: Vec<String>,
  pub example_error: String,
  /// What the judge reads after the error text, and no row prints.
  pub context: String,
}

impl CollectedSignature {
  /// An empty signature of `source`, for the sources that fill their rows whole.
  pub(crate) fn new(signature: String, source: Source, kind: &str) -> CollectedSignature {
    CollectedSignature {
      signature,
      source,
      kind: kind.to_string(),
      cause_line: String::new(),
      no_cause: None,
      count: 0,
      examples: Vec::new(),
      example_error: String::new(),
      context: String::new(),
    }
  }
}
