//! The plan-registry reader of the test stack: it answers the session's `plans.json` the way the server's artifacts
//! package does, so an agent archive's plan blockers read what a test wrote there.

use std::fs;
use std::path::Path;

use charliebot_services::hooks::PLAN_REGISTRY_FILE;
use charliebot_services::{HookError, RuntimeHooks};
use serde_json::Value;

/// The plans of the session's `plans.json`, or `None` when the session holds no registry file.
fn read_plans(session_dir: &Path) -> anyhow::Result<Option<Vec<Value>>> {
  let path = session_dir.join(PLAN_REGISTRY_FILE);
  if !path.exists() {
    return Ok(None);
  }
  let registry: Value = serde_json::from_slice(&fs::read(path)?)?;
  Ok(registry["plans"].as_array().cloned())
}

/// Registers the reader that answers each session's plan registry file.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.plan_registry(read_plans)
}
