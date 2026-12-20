//! The cron scheduler the registrations share. The wiring fills the task objects after the hooks freeze, so the
//! scheduler is built on its first use, over the objects the wiring has filled by then.

use std::sync::{Arc, OnceLock};

use charliebot_services::Late;
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::fire_runs::FireRuns;
use crate::scheduler::CronScheduler;

/// One scheduler, shared by the routes, the lifecycle service and the test seams that read it.
#[derive(Clone)]
pub struct LateScheduler {
  tasks: Late<TaskRuntime>,
  built: Arc<OnceLock<Arc<CronScheduler>>>,
}

impl LateScheduler {
  pub fn new(tasks: Late<TaskRuntime>) -> Self {
    Self { tasks, built: Arc::new(OnceLock::new()) }
  }

  /// The shared scheduler. The first call builds it over the task objects.
  pub fn get(&self) -> Arc<CronScheduler> {
    Arc::clone(
      self
        .built
        .get_or_init(|| Arc::new(CronScheduler::new(self.tasks.get(), FireRuns::default()))),
    )
  }
}
