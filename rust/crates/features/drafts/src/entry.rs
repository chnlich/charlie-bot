//! The drafts package's registrations: the draft routes and the turn contribution.

use std::sync::Arc;

use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::api;
use crate::ops::DraftsOps;
use crate::turn_contribution::DraftsTurnContribution;

/// `register`: the draft routes and the chat renderers.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  let router_tasks = tasks.clone();
  registry.router_patterns(
    move |features| {
      let tasks = router_tasks.get();
      api::routes(features, &tasks.dispatch, &tasks.pool)
    },
    api::ROUTE_PATTERNS,
  )?;
  registry.register_draft_ops(Arc::new(DraftsOps { tasks: tasks.clone() }))?;
  registry.turn_contribution("drafts", Arc::new(DraftsTurnContribution))
}
