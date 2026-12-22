//! The `reason` of an `auto_reply_skipped` row: why a Slack message to the operator has no reply draft. The auto-reply
//! handler writes it; the handler and the auto-reply list read it back from the session log.

/// The reason a skipped row holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowReason {
  /// The message is sensitive.
  Sensitive,
  /// The message came from outside, or from a conversation whose sharing is unknown.
  External,
  /// No reply is wanted.
  NoReply,
  /// No reply could be written.
  Undecided,
}

impl RowReason {
  const ALL: [RowReason; 4] =
    [RowReason::Sensitive, RowReason::External, RowReason::NoReply, RowReason::Undecided];

  /// The text the row stores.
  pub fn as_str(self) -> &'static str {
    match self {
      RowReason::Sensitive => "sensitive",
      RowReason::External => "external",
      RowReason::NoReply => "no_reply",
      RowReason::Undecided => "undecided",
    }
  }

  /// The reason a stored text names, or `None` for a text no reason stores.
  pub fn from_stored(text: &str) -> Option<RowReason> {
    Self::ALL.into_iter().find(|reason| reason.as_str() == text)
  }
}
