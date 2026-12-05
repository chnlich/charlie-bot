//! The disk-sweep package's registrations: the `disk_sweep:` config section and the scheduled handler that runs the
//! sweep.

use std::sync::Arc;
use std::time::Instant;

use charliebot_registry::FeatureContext;
use charliebot_registry::{Registry, RegistryError};
use chrono::Utc;
use futures_util::FutureExt;

use crate::standing::deadline::{Deadline, SystemClock};
use crate::{config, sweep};

/// `register`: the `disk_sweep:` config section and the scheduled handler `disk_sweep`, which the cron scheduler fires
/// for a task whose `handler` names it.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.config_section(config::section())?;
  registry.scheduled_handler("disk_sweep", run_handler)
}

fn run_handler(context: Arc<FeatureContext>) -> futures_util::future::BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let started = Instant::now();
    let cfg = context.config.get()?;
    let roots = sweep::SweepRoots::from_config(&cfg);
    let deadline = Deadline::start_at(Arc::new(SystemClock), started, roots.disk_sweep.run_deadline_seconds);
    let remove_worktree = context.registry.worktree_remover()?;
    let report = sweep::run_sweep(roots, sweep::SweepMode::Apply, Utc::now(), deadline, remove_worktree).await?;
    handler_result(&report)
  }
  .boxed()
}

/// The handler's result: a run with a failed path or a stop stays an error, and the summary a clean run reports follows
/// the failure and stop lines, so the scheduler's error event still carries it.
pub(crate) fn handler_result(report: &sweep::SweepReport) -> anyhow::Result<String> {
  let mut problems = Vec::new();
  let failures = report.failures();
  if !failures.is_empty() {
    problems.push(format!("disk_sweep failed: {}", failures.join("; ")));
  }
  if let Some(reason) = &report.stopped {
    problems.push(format!("disk_sweep stopped: {reason}"));
  }
  let summary = report.apply_summary();
  if problems.is_empty() {
    return Ok(summary);
  }
  problems.push(summary);
  anyhow::bail!("{}", problems.join("\n"))
}
