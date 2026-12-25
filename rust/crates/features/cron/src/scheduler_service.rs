use std::sync::Mutex;
use std::time::Duration;

use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_services::service_names;
use futures_util::future::BoxFuture;
use tokio::task::JoinHandle;

use crate::late_scheduler::LateScheduler;
use crate::must_schedule;

/// How long a fire run (a scheduled handler run or a task's tick work) may finish after the stop begins; a run still
/// going then is aborted.
const FIRE_RUN_STOP_GRACE: Duration = Duration::from_secs(2);

/// The scheduler lifecycle registration (`service` phase `Ready`): it starts the scheduler's tick loop once recovery has
/// finished, and stops the loop and its fire runs.
pub struct SchedulerService {
  scheduler: LateScheduler,
  task: Mutex<Option<JoinHandle<()>>>,
}

impl SchedulerService {
  pub fn new(scheduler: LateScheduler) -> Self {
    Self { scheduler, task: Mutex::new(None) }
  }
}

impl Service for SchedulerService {
  fn name(&self) -> &'static str {
    service_names::SCHEDULER
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      ctx.recovery_done.await;
      let scheduler = self.scheduler.get();
      // The first build of the task-tree index starts here, on a thread of its own: the port does
      // not wait for it, and a request that arrives during it waits for this build instead of
      // starting another.
      scheduler
        .features
        .store
        .spawn_tree_index_prewarm()
        .expect("the tree index build thread starts");
      scheduler.reconcile_default_manager().await?;
      self.scheduler.get().report_machinery_literals().await;
      must_schedule::report_at_start(&self.scheduler.get(), &ctx.features).await;
      // Before the first tick, so a run that the tick starts is not taken for a cut one.
      scheduler.fail_cut_handler_runs().await;
      let run_scheduler = self.scheduler.get();
      let task = tokio::spawn(async move { run_scheduler.loop_forever().await });
      *self.task.lock().expect("scheduler task mutex is not poisoned") = Some(task);
      tracing::info!("scheduler_started");
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let task = { self.task.lock().expect("scheduler task mutex is not poisoned").take() };
      if let Some(task) = task.as_ref() {
        task.abort();
      }
      let scheduler_result: anyhow::Result<()> = if let Some(task) = task
        && let Err(error) = task.await
        && !error.is_cancelled()
      {
        Err(error.into())
      } else {
        Ok(())
      };
      let handler_result = self.scheduler.get().fire_runs().stop(FIRE_RUN_STOP_GRACE).await;
      scheduler_result?;
      handler_result?;
      tracing::info!("scheduler_stopped");
      Ok(())
    })
  }
}
