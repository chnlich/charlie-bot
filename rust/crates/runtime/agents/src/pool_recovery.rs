//! The recovery time a pool names when none of its members is selectable.
//!
//! The "no selectable member" error lists each member's cooling end or usage reset. This module reads the same times,
//! so an owner that retries a turn can wait for the earliest one the error names.

use charliebot_core::config::CharlieBotConfig;
use charliebot_registry::context::FeatureContext;
use charliebot_store::metadata::UtcDateTime;

use crate::backend_availability;
use crate::model_pool;

/// The earliest time that a member of the pool `backend_id` names as its recovery: the cooling end its availability
/// record states, or else the earliest reset its usage reading states. `backend_id` may name a pool or a single option.
/// `None` when no member names a time.
pub fn earliest_recovery(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  backend_id: &str,
) -> anyhow::Result<Option<UtcDateTime>> {
  let pool = model_pool::selection_pool_for_id(cfg, backend_id)?;
  let availability = backend_availability::backend_availability(features)?;
  let now = UtcDateTime::now();
  let mut earliest: Option<UtcDateTime> = None;
  for member in &pool.members {
    let named = match availability.row(&member.backend).filter(|row| row.out_until.into_inner() > now.into_inner()) {
      Some(row) => Some(row.out_until),
      None => model_pool::member_reading(cfg, &features.registry, &member.backend, now)?
        .and_then(|reading| reading.earliest_reset()),
    };
    if let Some(named) = named {
      earliest = Some(earliest.map_or(named, |best| best.min(named)));
    }
  }
  Ok(earliest)
}
