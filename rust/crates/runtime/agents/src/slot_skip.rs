//! What a slot selection reports about a slot: the [`Skip`] record a left-out slot carries, the [`left_out`]
//! constructor every reason shares, and the [`slot_text`] a slot prints in logs.

use charliebot_core::slot::Slot;
use charliebot_core::utc_datetime::UtcDateTime;

use crate::quota_ledger::CooldownReason;

/// A slot the selection did not take, with the reason and the moment it recovers, when it states one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skip {
  /// The slot the selection left out.
  pub slot: Slot,
  /// Why it was left out, in the words the pool error carries.
  pub reason: String,
  /// The same reason as a switch event names it: `quota_error`, `access_refused`, `token_short`, and so on.
  pub code: &'static str,
  /// The moment the slot is expected to be usable again, when the reason states one.
  pub recovers_at: Option<UtcDateTime>,
}

impl Skip {
  /// Whether the slot is out only until time passes: a spent quota or a cooling provider error.
  pub fn passes_with_time(&self) -> bool {
    CooldownReason::from_event_reason(self.code).is_some()
  }
}

/// The skip record of `slot` for `reason`, coded `code`, recovering at `recovers_at` when the reason states one.
pub(crate) fn left_out(
  slot: &Slot,
  reason: &str,
  code: &'static str,
  recovers_at: Option<UtcDateTime>,
) -> Skip {
  Skip { slot: slot.clone(), reason: reason.to_string(), code, recovers_at }
}

/// The text of a slot in logs: its option, then its login or `-`.
pub fn slot_text(slot: &Slot) -> String {
  format!("{}/{}", slot.option_id, slot.account_label.as_deref().unwrap_or("-"))
}
