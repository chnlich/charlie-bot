use std::sync::{Arc, Mutex};

use charliebot_registry::service_names;
use charliebot_registry::wiring::{Phase, Service, ServiceContext};
use futures_util::future::BoxFuture;
use tokio::task::JoinHandle;

use crate::handler_runs::HandlerRuns;
use crate::must_schedule;
use crate::scheduler::CronScheduler;

/// The scheduler lifecycle registration (`service` phase `Ready`).
#[derive(Default)]
pub struct SchedulerService {
  task: Mutex<Option<JoinHandle<()>>>,
  handler_runs: HandlerRuns,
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
      let scheduler = CronScheduler::with_handler_runs(Arc::clone(&ctx.features), self.handler_runs.clone());
      ctx.features.startup.insert(scheduler.clone())?;
      scheduler.report_machinery_literals().await;
      must_schedule::report_at_start(&scheduler, &ctx.features).await;
      let run_scheduler = scheduler.clone();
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
      let handler_result = self.handler_runs.stop().await;
      scheduler_result?;
      handler_result?;
      tracing::info!("scheduler_stopped");
      Ok(())
    })
  }
}
