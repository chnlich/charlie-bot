//! The hourly remote-tree sweep: the scheduled handler `remote_tree_sweep` runs the remote runner's `--sweep` mode on the
//! build host's trees, and stops that run when it passes its time cap.

use std::sync::Arc;
use std::time::Duration;

use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;

use self::run::run_sweep;

mod run;

/// The longest one sweep may run before its process group is stopped. The slowest sweep measured on the build host took
/// 138 seconds, so the cap leaves about four times that.
const SWEEP_CAP: Duration = Duration::from_secs(600);

/// Registers the scheduled handler `remote_tree_sweep`, which the cron scheduler fires for a task whose `handler` names
/// it.
pub(crate) fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.scheduled_handler("remote_tree_sweep", run_handler)
}

fn run_handler(
  context: Arc<FeatureContext>,
  _args: serde_json::Map<String, serde_json::Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let cfg = context.config.get()?;
    run_sweep(context.services.repo_root.path(), &cfg.charliebot_home, SWEEP_CAP).await
  }
  .boxed()
}
