//! The one "needs you" classification of a status row.
//!
//! A row's state is the state its latest check or attempt left. The page and `GET /api/host-auth/status` both read the
//! states this module assigns. A row that needs the user on the page needs them in the status JSON too. The vocabulary
//! itself lives in the registry, which the other features read it from.

pub use charliebot_services::host_row::{Finding, RowState};

use crate::probe::ProbeStatus;

/// The state a finding leaves its row in. A probe that answers `needs-okta`, `needs-interactive-auth` or
/// `router-rejected` needs the user. A check that cannot run, a start or a link probe that gives no link, and a check
/// that fails after its login approved are broken. The login entry itself does not work. A check that a Start ended,
/// or one with nothing to read, answers unchecked.
pub fn classify_row_attention(finding: Finding) -> RowState {
  match finding {
    Finding::Probe(status) => match status {
      ProbeStatus::Ok => RowState::Ok,
      ProbeStatus::Unreachable => RowState::Unreachable,
      ProbeStatus::NeedsOkta | ProbeStatus::NeedsInteractiveAuth | ProbeStatus::RouterRejected => {
        RowState::NeedsUser
      }
    },
    Finding::Check { exit: Some(0) } | Finding::CheckAfterApproval { exit: Some(0) } => {
      RowState::Ok
    }
    Finding::Check { .. } => RowState::NeedsUser,
    Finding::CheckAfterApproval { .. }
    | Finding::CannotRun
    | Finding::StartFailed
    | Finding::LinkNotFound => RowState::Broken,
    Finding::Superseded | Finding::NothingRead => RowState::Unchecked,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn each_broken_cause_is_broken() {
    assert_eq!(classify_row_attention(Finding::CannotRun), RowState::Broken);
    assert_eq!(classify_row_attention(Finding::StartFailed), RowState::Broken);
    assert_eq!(
      classify_row_attention(Finding::CheckAfterApproval { exit: Some(2) }),
      RowState::Broken
    );
    assert_eq!(
      classify_row_attention(Finding::CheckAfterApproval { exit: None }),
      RowState::Broken
    );
    assert_eq!(classify_row_attention(Finding::LinkNotFound), RowState::Broken);
  }

  #[test]
  fn each_needs_user_cause_asks_the_user() {
    for status in
      [ProbeStatus::NeedsOkta, ProbeStatus::NeedsInteractiveAuth, ProbeStatus::RouterRejected]
    {
      assert_eq!(classify_row_attention(Finding::Probe(status)), RowState::NeedsUser, "{status:?}");
    }
    assert_eq!(classify_row_attention(Finding::Check { exit: Some(1) }), RowState::NeedsUser);
    assert_eq!(classify_row_attention(Finding::Check { exit: None }), RowState::NeedsUser);
  }

  #[test]
  fn a_passing_check_is_available_and_an_unreachable_host_is_unreachable() {
    assert_eq!(classify_row_attention(Finding::Probe(ProbeStatus::Ok)), RowState::Ok);
    assert_eq!(classify_row_attention(Finding::Check { exit: Some(0) }), RowState::Ok);
    assert_eq!(classify_row_attention(Finding::CheckAfterApproval { exit: Some(0) }), RowState::Ok);
    assert_eq!(
      classify_row_attention(Finding::Probe(ProbeStatus::Unreachable)),
      RowState::Unreachable
    );
  }

  #[test]
  fn a_superseded_check_leaves_its_row_unchecked() {
    assert_eq!(classify_row_attention(Finding::Superseded), RowState::Unchecked);
  }
}
