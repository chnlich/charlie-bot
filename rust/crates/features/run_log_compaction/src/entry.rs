//! The run-log-compaction package's registration: the cron handler that compacts finished run logs.

use std::sync::Arc;

use charliebot_registry::FeatureContext;
use charliebot_registry::{Registry, RegistryError};
use futures_util::FutureExt;

use crate::compaction;

/// The registration of the `run_log_compaction` cron handler. Without a cron task that names it, finished runs' logs
/// grow without bound, so the cron config check requires one.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.scheduled_handler("run_log_compaction", run_handler)?;
  registry.must_be_scheduled("run_log_compaction")
}

fn run_handler(context: Arc<FeatureContext>) -> futures_util::future::BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let sessions_dir = context.config.get()?.sessions_dir();
    compaction::run(sessions_dir).await
  }
  .boxed()
}
