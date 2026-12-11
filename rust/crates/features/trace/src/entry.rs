//! The trace feature's entry for the package registry: `register` adds the Perfetto router and the merge-pool service.

use std::sync::Arc;

use charliebot_services::{HookError, RuntimeHooks};

use crate::api;
use crate::merge::MergePool;

pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(api::router, api::matches)?;
  registry.service(Arc::new(MergePool))?;
  Ok(())
}
