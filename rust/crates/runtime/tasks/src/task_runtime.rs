//! The task objects of one server process, built once at boot. They refer to one another: the completion owner reads
//! the dispatcher and the trigger owner, and the dispatcher holds the completion. The builder sets the completion's
//! dispatcher once the dispatcher exists, so each object is built from values that already exist.

use std::sync::Arc;

use axum::extract::FromRef;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::usage::SessionUsage;
use charliebot_services::FeatureContext;

use crate::completion::TaskCompletion;
use crate::dispatch::Dispatcher;
use crate::execution::TaskExecutionAdapter;
use crate::master_queue::MasterQueue;

/// The task objects that the routes, the recovery steps and the trigger owner share.
pub struct TaskRuntime {
  /// The feature context the task objects read the store, the config and the runtime services from.
  pub features: Arc<FeatureContext>,
  /// The process-wide backend pool that picks each unpinned run's member.
  pub pool: Arc<BackendPool>,
  pub queue: Arc<MasterQueue>,
  pub completion: Arc<TaskCompletion>,
  pub dispatch: Arc<Dispatcher>,
  pub adapter: Arc<TaskExecutionAdapter>,
}

impl TaskRuntime {
  /// Build the task objects over the feature context, the process-wide backend pool and the session usage owner.
  pub fn build(
    features: Arc<FeatureContext>,
    pool: Arc<BackendPool>,
    usage: Arc<SessionUsage>,
  ) -> Self {
    let queue = Arc::new(MasterQueue::new(Arc::clone(&pool), usage));
    Self::over_queue(features, pool, queue)
  }

  /// The task objects over `queue`, which the caller built over `pool`.
  pub(crate) fn over_queue(
    features: Arc<FeatureContext>,
    pool: Arc<BackendPool>,
    queue: Arc<MasterQueue>,
  ) -> Self {
    let (completion, dispatch) = TaskCompletion::with_dispatcher(Arc::clone(&features));
    let adapter = Arc::new(TaskExecutionAdapter::new(
      Arc::clone(&features),
      Arc::clone(&pool),
      Arc::clone(&completion),
      Arc::clone(&queue),
      Arc::clone(&dispatch),
    ));
    dispatch.set_executor(Some(adapter.clone()));
    Self { features, pool, queue, completion, dispatch, adapter }
  }
}

/// The state of the task routes: the task objects, from which the handlers read the feature context and each object.
#[derive(Clone)]
pub struct TaskRouteState(pub Arc<TaskRuntime>);

impl FromRef<TaskRouteState> for Arc<FeatureContext> {
  fn from_ref(state: &TaskRouteState) -> Self {
    Arc::clone(&state.0.features)
  }
}

impl FromRef<TaskRouteState> for Arc<TaskRuntime> {
  fn from_ref(state: &TaskRouteState) -> Self {
    Arc::clone(&state.0)
  }
}
