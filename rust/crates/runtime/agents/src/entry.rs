//! The agents crate's hook contributions: the local work guard's variables for every agent child process, and the
//! session metadata that the backend pool and the model pool own.

use charliebot_services::{HookError, RuntimeHooks};

use crate::{local_work_guard, model_pool};

/// Register the child-process environment edit and the session metadata slots of the agent pools.
pub fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.child_env("local_work_guard", local_work_guard::child_env)?;
  model_pool::register(hooks)
}
