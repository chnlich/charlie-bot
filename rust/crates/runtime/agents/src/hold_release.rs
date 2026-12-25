//! When a newer usage reading lifts a quota hold before its end.
//!
//! A hold keeps a login out until the reset its refusal named. The provider can clear the login's use earlier, so a
//! reading sampled after the refusal that shows use left in every window outranks the hold. A new refusal records a
//! newer `recorded_at`, so a refusal that the reading does not show costs at most one more try for each reading.

use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::QuotaWindowReading;

use crate::quota_ledger::{CooldownReason, LedgerEntry};

/// Whether the reading of `windows`, sampled at `sampled_at`, lifts `hold`. Only a quota error is lifted, and a reading
/// with no live window shows nothing.
pub fn lifts(
  hold: &LedgerEntry,
  windows: &[QuotaWindowReading],
  sampled_at: Option<UtcDateTime>,
) -> bool {
  hold.reason == CooldownReason::QuotaError
    && sampled_at.is_some_and(|sampled_at| sampled_at > hold.recorded_at)
    && !windows.is_empty()
    && windows.iter().all(|window| window.utilization < 1.0)
}
