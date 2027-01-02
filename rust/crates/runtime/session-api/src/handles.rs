//! The handles the session routes read: the feature context, the task objects, the trigger manager and the session usage
//! owner. The server builds them once; each session route reads the ones it needs from the router state.

use std::sync::Arc;

use axum::extract::FromRef;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::usage::SessionUsage;
use charliebot_services::FeatureContext;
use charliebot_tasks::completion::PendingTriggerCancel;
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_triggers::triggers::TriggerManager;

/// The handles over `features` with `pool` as the backend pool, built in the order the server builds them: the task
/// objects, then the trigger manager over their dispatcher, then the trigger owner that cancels through the manager.
pub fn build_handles(features: Arc<FeatureContext>, pool: Arc<BackendPool>) -> Arc<Handles> {
  let usage = Arc::new(SessionUsage::new(
    Arc::clone(&features.config),
    Arc::clone(&features.store),
    Arc::clone(&features.hooks),
  ));
  let tasks = Arc::new(TaskRuntime::build(Arc::clone(&features), pool, Arc::clone(&usage)));
  let triggers = Arc::new(TriggerManager::new(Arc::clone(&features), Arc::clone(&tasks.dispatch)));
  triggers.bind_delegate_runtime(&tasks);
  tasks.completion.set_trigger_owner(Arc::clone(&triggers) as Arc<dyn PendingTriggerCancel>);
  Arc::new(Handles { features, tasks, triggers, usage })
}

/// The shared objects of the session routes.
pub struct Handles {
  pub features: Arc<FeatureContext>,
  pub tasks: Arc<TaskRuntime>,
  pub triggers: Arc<TriggerManager>,
  pub usage: Arc<SessionUsage>,
}

/// The router state of every session route.
#[derive(Clone)]
pub struct SessionRouteState(pub Arc<Handles>);

impl FromRef<SessionRouteState> for Arc<FeatureContext> {
  fn from_ref(state: &SessionRouteState) -> Self {
    Arc::clone(&state.0.features)
  }
}
