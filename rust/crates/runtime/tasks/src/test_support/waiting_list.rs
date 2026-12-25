//! The Waiting on you list reader of a test stack that stores no web status: every session waits on nothing.

use charliebot_services::{HookError, RuntimeHooks};

/// Registers the reader that answers an empty list for every session.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.waiting_list(|_| Ok(false))
}
