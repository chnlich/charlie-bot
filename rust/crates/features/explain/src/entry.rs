//! The explain feature's entry for the package registry. `register` adds the one router, and the registry reads
//! the paths it claims from `ROUTE_PATTERNS`.

use std::sync::Arc;

use axum::Router;
use axum::extract::FromRef;
use axum::routing::post;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_compat::routing::{get_only, refuse_other_methods};
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::api;

const EXPLAIN_PATH: &str = "/api/sessions/{session_id}/explain";
const EXPLAIN_STATUS_PATH: &str = "/api/sessions/{session_id}/explain/status";

/// The paths the explain router mounts. The registry answers the trailing-slash redirect's claim from them.
const ROUTE_PATTERNS: &[&str] = &[EXPLAIN_PATH, EXPLAIN_STATUS_PATH];

/// `register`: the router under `/api/sessions`, over the backend pool that picks the explain member.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  let router_tasks = tasks.clone();
  registry
    .router_patterns(move |features| routes(features, &router_tasks.get().pool), ROUTE_PATTERNS)
}

/// The explain routes, with the feature context as their state. The 405 body names the first route of a path that
/// matches it, so the POST route's allow list answers the explain path, and the status path names its GET.
/// The state of the explain routes: the feature context and the backend pool.
#[derive(Clone)]
struct ExplainRouteState {
  features: Arc<FeatureContext>,
  pool: Arc<BackendPool>,
}

impl FromRef<ExplainRouteState> for Arc<FeatureContext> {
  fn from_ref(state: &ExplainRouteState) -> Self {
    Arc::clone(&state.features)
  }
}

impl FromRef<ExplainRouteState> for Arc<BackendPool> {
  fn from_ref(state: &ExplainRouteState) -> Self {
    Arc::clone(&state.pool)
  }
}

pub(crate) fn routes(features: &Arc<FeatureContext>, pool: &Arc<BackendPool>) -> Router {
  Router::new()
    .route(
      EXPLAIN_PATH,
      refuse_other_methods(post(api::post_explain).get(api::get_explain), "POST"),
    )
    .route(EXPLAIN_STATUS_PATH, get_only(api::get_explain_status))
    .with_state(ExplainRouteState { features: Arc::clone(features), pool: Arc::clone(pool) })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn registers_one_router_that_claims_the_explain_paths_only() {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.explain", |hooks| {
        register(hooks, &charliebot_services::Late::default())
      })
      .expect("the explain router registers");

    let routers = registry.routers();
    assert_eq!(routers.len(), 1);
    assert!(routers[0].claims("/api/sessions/s/explain"));
    assert!(routers[0].claims("/api/sessions/s/explain/status"));
    assert!(!routers[0].claims("/api/sessions/s"));
    assert!(!routers[0].claims("/api/sessions//explain"));
    assert!(!routers[0].claims("/api/sessions/s/explain/other"));
  }
}
