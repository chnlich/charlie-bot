//! Record a run's member failure against the slot that actually ran it.
//!
//! The session's selected account identifies account-backed slots. Recording against that slot leaves other logins
//! eligible and shares account-wide quota through the provider's bucket mapping.

use anyhow::anyhow;
use charliebot_core::slot::QuotaBucketKey;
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
) -> anyhow::Result<LedgerEntry> {
  let reason = CooldownReason::from_event_reason(reason)
    .ok_or_else(|| anyhow!("failure reason '{reason}' names no cooldown reason"))?;
  let buckets = selector.buckets(slot)?;
  let bucket = match reason {
    CooldownReason::AccessRefused => {
      buckets.iter().find(|bucket| matches!(bucket, QuotaBucketKey::Account { .. })).or_else(|| buckets.last())
    }
    _ => {
      buckets.iter().rev().find(|bucket| matches!(bucket, QuotaBucketKey::Account { .. })).or_else(|| buckets.last())
    }
  }
  .ok_or_else(|| anyhow!("slot {} has no quota bucket", slot.option_id))?;
  selector.ledger().record(bucket.clone(), reason, detail, resets_at, now)
}

/// Record `reason` on the slot `session` ran as `backend_id`.
pub fn record_session_failure(
  selector: &SlotSelector<'_>,
  session: &SessionMetadata,
  backend_id: &str,
  reason: &str,
  detail: &str,
  resets_at: Option<UtcDateTime>,
  now: UtcDateTime,
) -> anyhow::Result<LedgerEntry> {
  let failed = model_pool::slot_for_session_member(selector, selector.config(), session, backend_id)?;
  record_slot_failure(selector, &failed, reason, detail, resets_at, now)
}
