//! The agents crate's hook contributions: the session cgroup sweep before recovery, the local work guard's variables for
//! every agent child process, and the session metadata that the backend pool and the model pool own.

use std::sync::Arc;

use charliebot_services::{HookError, RuntimeHooks};

use crate::{agent_environment, local_work_guard, model_pool};

/// Register the session cgroup sweep, the child-process environment edit and the session metadata slots of the agent
/// pools.
pub fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.pre_recovery_step("session_cgroups", Arc::new(agent_environment::session_cgroup_step))?;
  hooks.child_env("local_work_guard", local_work_guard::child_env)?;
  model_pool::register(hooks)
}
