//! The recovery time a pool names when none of its members is selectable.
//!
//! The "no selectable member" error lists each member's recovery. This module reads the same times, so an owner that
//! retries a turn can wait for the earliest one the error names.

use charliebot_core::config::CharlieBotConfig;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};

use crate::backend_pool::BackendPool;
use crate::model_pool::session_look;

/// The earliest time that a slot of the session's backend names as its recovery: the cooldown end its ledger entry
/// states, or the reset its usage reading states. The backend may be a pool or a single option. `None` when no slot
/// names a time.
pub fn earliest_recovery(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
) -> anyhow::Result<Option<UtcDateTime>> {
  let selector = pool.selector(cfg);
  let selection = selector.peek(&meta.backend, &session_look(meta, UtcDateTime::now()))?;
  Ok(selection.skipped.iter().filter_map(|skip| skip.recovers_at).min())
}
