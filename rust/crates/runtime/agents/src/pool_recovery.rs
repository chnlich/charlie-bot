//! The recovery time a pool names when none of its members is selectable.
//!
//! The "no selectable member" error lists each member's recovery. This module reads the same times, so an owner that
//! retries a turn can wait for the earliest one the error names.

use charliebot_core::config::CharlieBotConfig;
use charliebot_registry::context::FeatureContext;
use charliebot_store::metadata::UtcDateTime;

use crate::slot_selector::{SelectionContext, SlotSelector};

/// The earliest time that a slot of the pool `backend_id` names as its recovery: the cooldown end its ledger entry
/// states, or the reset its usage reading states. `backend_id` may name a pool or a single option. `None` when no slot
/// names a time.
pub fn earliest_recovery(
  features: &FeatureContext,
  cfg: &CharlieBotConfig,
  backend_id: &str,
) -> anyhow::Result<Option<UtcDateTime>> {
  let selector = SlotSelector::from_features(features, cfg)?;
  let selection = selector.peek(backend_id, &SelectionContext::new(UtcDateTime::now()))?;
  Ok(selection.skipped.iter().filter_map(|skip| skip.recovers_at).min())
}
