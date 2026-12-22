//! The sessions that enabled scheduled tasks bind, read for owners that do not read the cron files themselves: a
//! handler's feature, and the archive of `runtime/tasks`.

use charliebot_services::FeatureContext;
use charliebot_services::hooks::BoundTask;

use crate::config::ScheduledTaskConfig;
use crate::loader;

/// The enabled tasks that bind a session and that `selects` accepts, in the order of their files. A task whose file is
/// broken is left out, and each broken file is logged, as the scheduler logs it.
fn enabled_bindings(
  features: &FeatureContext,
  selects: impl Fn(&ScheduledTaskConfig) -> bool,
) -> anyhow::Result<Vec<BoundTask>> {
  let cfg = features.config.get()?;
  let snapshot = loader::read_snapshot(features, &cfg)?;
  for error in &snapshot.errors {
    tracing::warn!(task = %error.name, error = %error.error, "task_binding_invalid_task_skipped");
  }
  Ok(
    snapshot
      .tasks
      .into_iter()
      .filter(|task| task.enabled && selects(task))
      .filter_map(|task| {
        task.session_id.map(|session_id| BoundTask { task: task.name, session_id })
      })
      .collect(),
  )
}

/// Every enabled task that binds a session. The hooks reader `bound_tasks` is this function.
pub fn bound_tasks(features: &FeatureContext) -> anyhow::Result<Vec<BoundTask>> {
  enabled_bindings(features, |_| true)
}

/// The session ids that the enabled tasks running `handler` bind, in the order of their files. The hooks reader
/// `handler_sessions` is this function.
pub fn bound_sessions(features: &FeatureContext, handler: &str) -> anyhow::Result<Vec<String>> {
  let bound = enabled_bindings(features, |task| task.handler.as_deref() == Some(handler))?;
  Ok(bound.into_iter().map(|bound| bound.session_id).collect())
}
