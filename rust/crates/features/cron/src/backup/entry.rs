//! The backup's registration: the `backup` config section and its scheduled handler.

use std::sync::Arc;

use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::backup::config;
use crate::backup::{PartialSnapshot, run_snapshot};

/// The name a task's `handler` key uses for the backup.
pub(crate) const HANDLER_NAME: &str = "backup";

/// `register`: the `backup` config section and the scheduled handler `backup`, which the cron scheduler fires for a
/// task whose `handler` names it.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.config_section(config::section())?;
  registry.scheduled_handler(HANDLER_NAME, run_backup)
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

/// One DM to the host owner naming the failure; the DM of a [`PartialSnapshot`] opens with the saved snapshot.
async fn notify_failure(features: &FeatureContext, error: &anyhow::Error) {
  let text = if error.is::<PartialSnapshot>() {
    format!("CharlieBot backup: {error:#}")
  } else {
    format!("CharlieBot backup failed: {error:#}")
  };
  notify_owner(features, &text).await;
}

/// One DM to the host owner for a run that a crash of the server or the host cut off. `started` is the run time that
/// the run's slot holds.
pub(crate) async fn notify_cut(features: &FeatureContext, started: &str) {
  let text = format!(
    "CharlieBot backup was cut off: its run that started at or before {started} stopped when the server or its host \
     stopped. It is not run again by itself."
  );
  notify_owner(features, &text).await;
}

/// Sends one DM to the host owner. A DM that cannot be sent is logged and never replaces the backup's own outcome.
async fn notify_owner(features: &FeatureContext, text: &str) {
  let sent = match features.hooks.owner_dm_sender() {
    Ok(send) => send(features, text).await,
    Err(error) => Err(error),
  };
  match sent {
    Ok(ts) => tracing::info!(ts = %ts, "backup_failure_dm_sent"),
    Err(error) => tracing::warn!(error = %error, "backup_failure_dm_failed"),
  }
}
