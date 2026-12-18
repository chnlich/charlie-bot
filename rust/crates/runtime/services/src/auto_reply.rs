//! The automatic-send state of the Slack auto-reply, which the list page states in its header.

use charliebot_core::reply_to::Place;

/// Whether a session's cron task has the automatic replies on, and the places whose drafts go out by themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomaticState {
  pub enabled: bool,
  pub places: Vec<Place>,
}
