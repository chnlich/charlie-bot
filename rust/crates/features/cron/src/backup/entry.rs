//! The backup's registration: the `backup` config section and its scheduled handler.

use std::sync::Arc;

use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::backup::config;
use crate::backup::{PartialSnapshot, run_snapshot};

/// `register`: the `backup` config section and the scheduled handler `backup`, which the cron scheduler fires for a
/// task whose `handler` names it.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.config_section(config::section())?;
  registry.scheduled_handler("backup", run_backup)
}

/// The handler: one snapshot and its retention pass off the async runtime, then a DM to the host owner when either
/// fails or the run has problems to report ([`PartialSnapshot`]). A successful run sends nothing.
fn run_backup(
  context: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let features = Arc::clone(&context);
    let result = tokio::task::spawn_blocking(move || run_snapshot(&features))
      .await
      .expect("the backup task panicked");
    if let Err(error) = &result {
      notify_failure(&context, error).await;
    }
    result
  }
  .boxed()
}

/// One DM to the host owner naming the failure; the DM of a [`PartialSnapshot`] opens with the saved snapshot. A DM that cannot be sent is logged and never replaces the backup's own
/// error.
async fn notify_failure(features: &FeatureContext, error: &anyhow::Error) {
  let text = if error.is::<PartialSnapshot>() {
    format!("CharlieBot backup: {error:#}")
  } else {
    format!("CharlieBot backup failed: {error:#}")
  };
  let sent = match features.hooks.owner_dm_sender() {
    Ok(send) => send(features, &text).await,
    Err(error) => Err(error),
  };
  match sent {
    Ok(ts) => tracing::info!(ts = %ts, "backup_failure_dm_sent"),
    Err(error) => tracing::warn!(error = %error, "backup_failure_dm_failed"),
  }
}
