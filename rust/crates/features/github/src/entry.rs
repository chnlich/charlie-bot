//! The GitHub package's registration: the platform's draft support.

use charliebot_services::{HookError, RuntimeHooks};

use crate::draft;

/// `register`: the platform's draft support.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.draft_platform("github", draft::platform_factory())
}
