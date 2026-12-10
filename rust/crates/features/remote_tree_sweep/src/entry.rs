//! The remote-tree-sweep package's registration: the scheduled handler `remote_tree_sweep`, which the cron scheduler
//! fires for the hourly task whose `handler` names it.

use std::sync::Arc;
use std::time::Duration;

use charliebot_core::repo_root::RepoRoot;
use charliebot_registry::{FeatureContext, Registry, RegistryError};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;

use crate::run::run_sweep;

/// The longest one sweep may run before its process group is stopped. The slowest sweep measured on the build host took
/// 138 seconds, so the cap leaves about four times that.
const SWEEP_CAP: Duration = Duration::from_secs(600);

/// `register`: the scheduled handler `remote_tree_sweep`, which the cron scheduler fires for a task whose `handler`
/// names it.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.scheduled_handler("remote_tree_sweep", run_handler)
}

fn run_handler(context: Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let repo = context.startup.require::<RepoRoot>()?;
    let cfg = context.config.get()?;
    run_sweep(repo.path(), &cfg.charliebot_home, SWEEP_CAP).await
  }
  .boxed()
}
