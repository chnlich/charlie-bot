//! The auto-reply package's registrations: the list page and its operator routes, and the reminder row.

use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::{paths, reminder, routes};

/// `register`: the list page and its routes, which rule calls run through the task runtime's backend pool, and the
/// reminder row beside the other Waiting on you rows.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  let router_tasks = tasks.clone();
  registry.router_patterns(
    move |features| routes::routes(features, &router_tasks.get().pool),
    paths::ROUTE_PATTERNS,
  )?;
  registry.derived_waiting_items(reminder::READER_KEY, reminder::derived_waiting_rows)
}
