//! The improve package's registration: the improve routes and the sequence controller.

use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::{api, controller};

/// The improve routes and the improve sequence controller, registered together.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  let router_tasks = tasks.clone();
  registry.router(move |_| api::routes(&router_tasks.get()), api::matches)?;
  controller::register(registry, tasks)
}
