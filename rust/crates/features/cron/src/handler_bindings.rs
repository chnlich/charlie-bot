//! The sessions that enabled scheduled tasks bind to a named handler. A feature reads the log of such a session to
//! find what its handler wrote, without reading the cron files itself.

use charliebot_services::FeatureContext;

use crate::loader;

/// One enabled task that runs `handler` and binds the session `session_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerBinding {
  pub task: String,
  pub session_id: String,
}

/// The enabled tasks that run `handler` and bind a session, in the order of their files. A task whose file is broken
/// is left out, and each broken file is logged, as the scheduler logs it.
pub fn bindings(features: &FeatureContext, handler: &str) -> anyhow::Result<Vec<HandlerBinding>> {
  let cfg = features.config.get()?;
  let snapshot = loader::read_snapshot(features, &cfg)?;
  for error in &snapshot.errors {
    tracing::warn!(task = %error.name, error = %error.error, "handler_binding_invalid_task_skipped");
  }
  Ok(
    snapshot
      .tasks
      .into_iter()
      .filter(|task| task.enabled && task.handler.as_deref() == Some(handler))
      .filter_map(|task| {
        task.session_id.map(|session_id| HandlerBinding { task: task.name, session_id })
      })
      .collect(),
  )
}

/// The session ids of the bindings of `handler`, in the order of their files. The hooks reader `handler_sessions` is
/// this function.
pub fn bound_sessions(features: &FeatureContext, handler: &str) -> anyhow::Result<Vec<String>> {
  Ok(bindings(features, handler)?.into_iter().map(|binding| binding.session_id).collect())
}
