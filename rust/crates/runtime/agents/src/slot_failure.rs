//! Record a run's member failure against the slot that actually ran it.
//!
//! An explicit failing login identifies account-backed slots. Recording that slot leaves other logins eligible and
//! shares account-wide quota through the provider's bucket mapping.

use anyhow::anyhow;
use charliebot_core::config::PoolBilling;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};

use crate::model_pool;
use crate::quota_ledger::{CooldownReason, LedgerEntry};
use crate::slot_selector::SlotSelector;

/// Record `reason` against one already selected slot.
pub fn record_slot_failure(
  selector: &SlotSelector<'_>,
  slot: &charliebot_core::slot::Slot,
  reason: &str,
  detail: &str,
  resets_at: Option<UtcDateTime>,
  now: UtcDateTime,
) -> anyhow::Result<Option<LedgerEntry>> {
  let reason = CooldownReason::from_event_reason(reason)
    .ok_or_else(|| anyhow!("failure reason '{reason}' names no cooldown reason"))?;
  selector.record_failure(slot, None, reason, detail, resets_at, now)
}

/// Record `reason` on the slot `session` ran as `backend_id`.
#[allow(clippy::too_many_arguments)]
pub fn record_session_failure(
  selector: &SlotSelector<'_>,
  session: &SessionMetadata,
  backend_id: &str,
  account_label: Option<&str>,
  reason: &str,
  detail: &str,
  resets_at: Option<UtcDateTime>,
  now: UtcDateTime,
) -> anyhow::Result<Option<LedgerEntry>> {
  let option = selector
    .config()
    .get_backend_option(backend_id)
    .ok_or_else(|| anyhow!("backend '{backend_id}' names no backends.options entry"))?;
  let account_backed = selector
    .provider_of(option)
    .map(|provider| {
      provider
        .accounts_for_option(selector.config(), option)
        .map(|accounts| !accounts.is_empty() || option.billing == Some(PoolBilling::Subscription))
    })
    .transpose()?
    .unwrap_or(false);
  let failed = if account_backed {
    charliebot_core::slot::Slot { option_id: backend_id.to_string(), account_label: account_label.map(str::to_string) }
  } else {
    model_pool::slot_for_session_member(selector, selector.config(), session, backend_id)?
  };
  record_slot_failure(selector, &failed, reason, detail, resets_at, now)
}
