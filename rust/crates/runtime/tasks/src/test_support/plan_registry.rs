//! The plan-registry reader of the test stack: it answers the session's `plans.json` the way the server's artifacts
//! package does, so an agent archive's plan blockers read what a test wrote there.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use charliebot_services::hooks::PlanRegistryFn;
use charliebot_services::{HookError, RuntimeHooks};
use serde_json::Value;

/// The plans of the session's `plans.json`, or `None` when the session holds no registry file.
fn read_plans(session_dir: &Path) -> anyhow::Result<Option<Vec<Value>>> {
  let path = session_dir.join(charliebot_services::hooks::PLAN_REGISTRY_FILE);
  let text = match fs::read_to_string(&path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(anyhow::anyhow!("{} is unreadable: {error}", path.display())),
  };
  let data: Value = serde_json::from_str(&text).map_err(|error| {
    anyhow::anyhow!("{} holds an unreadable plan registry: {error}", path.display())
  })?;
  let plans =
    data.get("plans").ok_or_else(|| anyhow::anyhow!("{} has no plans key", path.display()))?;
  let plans = plans
    .as_array()
    .cloned()
    .ok_or_else(|| anyhow::anyhow!("{} holds plans that are not a list", path.display()))?;
  Ok(Some(plans))
}

/// Registers the reader that answers each session's plan registry file.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let read: PlanRegistryFn = read_plans;
  registry.plan_registry(read)
}
