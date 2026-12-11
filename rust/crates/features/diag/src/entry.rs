//! The diag package's registration: the `/api/diag` router and the guard start failure route.

use charliebot_services::{HookError, RuntimeHooks};

use crate::{api, guard_start};

/// `register`: the `/api/diag` router and the guard start failure route, nothing else.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(api::routes, api::matches)?;
  registry.router(guard_start::routes, guard_start::matches)
}
