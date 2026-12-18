//! The errors of a draft operation. The routes map each one to its HTTP status, and the program's automatic send matches
//! on the same values.

use charliebot_services::draft::DraftSendFailure;

#[derive(Debug)]
pub enum DraftError {
  /// The session is not in the store.
  SessionMissing,
  /// The session log holds no `draft_registered` with the draft id.
  NotRegistered(String),
  /// A `draft_sent` for the draft is already logged.
  AlreadySent(String),
  /// A later registered draft names this one in `replaces`.
  Replaced(String),
  /// The caller may not send this draft.
  NotPermitted(String),
  /// The request names a target, a body or a reply that the platform or the cold-read check refuses.
  Invalid(String),
  /// The platform failed to send. The `draft_failed` event is logged before this error is returned.
  Failed(DraftSendFailure),
  /// The automatic check could not decide. Nothing is posted or logged for the draft.
  Check(anyhow::Error),
  /// The store or a platform failed.
  Internal(String),
}
