//! The side question's entry for the package registry. `register` adds the one router, and the registry reads the
//! path it claims from `ROUTE_PATTERNS`.

use std::sync::Arc;

use axum::Router;
use axum::routing::post;
use charliebot_compat::routing::refuse_other_methods;
use charliebot_services::templating::TemplateValue;
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::ask;

const SIDE_QUESTION_PATH: &str = "/api/sessions/{session_id}/side-question";

const ROUTE_PATTERNS: &[&str] = &[SIDE_QUESTION_PATH];

/// `register`: the router under `/api/sessions`, over the task objects that hold the running turns, and the page
/// global that names the options the "Ask aside" button shows for. The chat scripts are a static tail, which sees the
/// globals and no page context.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  registry.template_global_stable("side_question_options", side_question_options)?;
  let router_tasks = tasks.clone();
  registry.router_patterns(move |_| routes(router_tasks.get()), ROUTE_PATTERNS)
}

pub(crate) fn routes(tasks: Arc<TaskRuntime>) -> Router {
  Router::new()
    .route(SIDE_QUESTION_PATH, refuse_other_methods(post(ask::post_side_question), "POST"))
    .with_state(tasks)
}

/// The ids of the options whose conversations can be forked for a side question.
pub(crate) fn side_question_options(features: &FeatureContext) -> Result<TemplateValue, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  let mut ids = Vec::new();
  for option in &cfg.backends.options {
    let lifecycle =
      features.hooks.lifecycle_for(&option.backend_type).map_err(|error| format!("{error:#}"))?;
    if lifecycle.side_fork(option).map_err(|error| format!("{error:#}"))?.is_some() {
      ids.push(option.id.clone());
    }
  }
  Ok(TemplateValue::from_serialize(ids))
}
