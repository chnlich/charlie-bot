//! The status holds reader of a test stack that stores no web status: every session lists no open work.

use charliebot_services::hooks::StatusHolds;
use charliebot_services::{HookError, RuntimeHooks};

/// Registers the reader that answers no open work for every session.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.status_holds(|_| Ok(StatusHolds { waiting: false, remaining: Vec::new() }))
}
