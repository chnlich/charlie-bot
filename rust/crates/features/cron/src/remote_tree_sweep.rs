//! The hourly remote-tree sweep: the scheduled handler `remote_tree_sweep` runs the remote runner's `--sweep` mode on the
//! build host's trees, and stops that run when it passes its time cap.

use std::sync::Arc;
use std::time::Duration;

use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use self::run::run_sweep;

mod run;

/// The longest one sweep may run before its process group is stopped. The slowest sweep measured on the build host took
/// 138 seconds, so the cap leaves about four times that.
const SWEEP_CAP: Duration = Duration::from_secs(600);
/// The part of the cap that the budget leaves out: the checks before the budget starts, and the last removal, which may
/// run past the budget.
const BUDGET_MARGIN: Duration = Duration::from_secs(30);
/// The time budget that run.sh gets: the cap less the margin. It is computed at compile time, so a cap shorter than the
/// margin does not build.
const SWEEP_BUDGET: Duration = Duration::from_secs(SWEEP_CAP.as_secs() - BUDGET_MARGIN.as_secs());

/// Registers the scheduled handler `remote_tree_sweep`, which the cron scheduler fires for a task whose `handler` names
/// it.
pub(crate) fn register(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.scheduled_handler("remote_tree_sweep", run_handler)
}

fn run_handler(
  context: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let cfg = context.config.get()?;
    run_sweep(context.services.repo_root.path(), &cfg.charliebot_home, SWEEP_CAP, SWEEP_BUDGET)
      .await
  }
  .boxed()
}
