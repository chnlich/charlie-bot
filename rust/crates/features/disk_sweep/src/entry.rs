//! The disk-sweep package's registrations: the `disk_sweep:` config section and the scheduled handler that runs the
//! sweep.

use std::sync::Arc;
use std::time::Instant;

use charliebot_services::FeatureContext;
use charliebot_services::{HookError, RuntimeHooks};
use chrono::Utc;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::standing::deadline::{Deadline, SystemClock};
use crate::{
  config,
  sweep::{self, SweepMode, SweepReport, SweepRoots},
};

/// `register`: the `disk_sweep:` config section and the scheduled handler `disk_sweep`, which the cron scheduler fires
/// for a task whose `handler` names it.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.config_section(config::section())?;
  registry.run_files_retention(config::run_files_retention_days)?;
  registry.scheduled_handler("disk_sweep", run_handler)
}

fn run_handler(
  context: Arc<FeatureContext>,
  _args: Map<String, Value>,
) -> BoxFuture<'static, anyhow::Result<String>> {
  async move {
    let started = Instant::now();
    let cfg = context.config.get()?;
    let roots = SweepRoots::from_config(&cfg);
    let deadline =
      Deadline::start_at(Arc::new(SystemClock), started, roots.disk_sweep.run_deadline_seconds);
    let remove_worktree = context.hooks.worktree_remover()?;
    let session_remove = context.hooks.session_path_remover();
    let report = sweep::run_sweep(
      roots,
      SweepMode::Apply,
      Utc::now(),
      deadline,
      remove_worktree,
      session_remove,
    )
    .await?;
    handler_result(&report)
  }
  .boxed()
}

/// The most failed paths the handler's error names. The record file holds one row for every path.
const NAMED_FAILURE_LIMIT: usize = 5;

/// The handler's result: a run with a failed path or a stop stays an error, and the summary a clean run reports follows
/// the failure and stop lines, so the scheduler's error event still carries it.
pub(crate) fn handler_result(report: &SweepReport) -> anyhow::Result<String> {
  let mut problems = Vec::new();
  let failures = report.failures();
  if !failures.is_empty() {
    let named = &failures[..failures.len().min(NAMED_FAILURE_LIMIT)];
    problems.push(format!(
      "disk_sweep failed: {}; total failures: {}",
      named.join("; "),
      failures.len()
    ));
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
