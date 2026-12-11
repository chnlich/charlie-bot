//! The failure-triage package's registration: this stateless half contributes no route and no service.

use charliebot_services::{HookError, RuntimeHooks};

/// `register`: this half contributes no route and no service.
pub fn register(_registry: &mut RuntimeHooks) -> Result<(), HookError> {
  Ok(())
}
