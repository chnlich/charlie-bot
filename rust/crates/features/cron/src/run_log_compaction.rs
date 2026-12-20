//! The `run_log_compaction` cron handler: a finished run's log files become `.zst` once its end is a day old.

mod compaction;

use std::sync::Arc;

use charliebot_services::FeatureContext;
use charliebot_services::{HookError, RuntimeHooks};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

/// The registration of the `run_log_compaction` cron handler. Without a cron task that names it, finished runs' logs
/// grow without bound, so the cron config check requires one.
pub(crate) fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.scheduled_handler("run_log_compaction", run_handler)?;
  registry.must_be_scheduled("run_log_compaction")
}

fn run_handler(
  context: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let sessions_dir = context.config.get()?.sessions_dir();
    compaction::run(sessions_dir).await
  }
  .boxed()
}
