//! The tasks package's contributions: the task routes, the delegation and ssh GPU guard config, the recovery and
//! let-go steps over the task objects, the worktree removal hook, the session archive metadata, the archive scanner, the
//! held-run reader and the worker's turn-end outputs check.

use std::sync::Arc;

use charliebot_services::held_run_hooks::{HeldRunReason, HeldRunsReader};
use charliebot_services::{HookError, Late, RuntimeHooks};

use crate::archive_scanner::SessionArchiveScanner;
use crate::expected_outputs_turn;
use crate::idle_compaction_startup::IdleCompactionStartupService;
use crate::task_runtime::TaskRuntime;
use crate::{
  delegate_origin, git, memo_size, recovery, review_verdict, routes, session_archive, ssh_gpu_guard,
};

/// The held-run reader over the task runtime: each held run's `held_reason`, read at the call.
struct HeldRuns(Late<TaskRuntime>);

impl HeldRunsReader for HeldRuns {
  fn held_run_reasons(&self) -> anyhow::Result<Vec<HeldRunReason>> {
    Ok(self.0.get().adapter.held_run_reasons()?)
  }
}

/// Register the task routes, the config sections, the recovery and let-go steps, the worktree removal hook, the session
/// archive metadata, the archive scanner, the idle compaction startup arm and the held-run reader. Each contribution reads
/// the task objects the server built.
pub fn register(hooks: &mut RuntimeHooks, runtime: &Late<TaskRuntime>) -> Result<(), HookError> {
  let router_runtime = runtime.clone();
  hooks.router_patterns(move |_| routes::routes(&router_runtime.get()), routes::ROUTE_PATTERNS)?;
  hooks.config_section(delegate_origin::section())?;
  hooks.config_section(ssh_gpu_guard::section())?;
  hooks.register_held_runs(Arc::new(HeldRuns(runtime.clone())))?;
  let recovery_runtime = runtime.clone();
  hooks.recovery_step(
    "task_recovery",
    Arc::new(move |_features| recovery::recovery_step(Arc::clone(&recovery_runtime.get().adapter))),
  )?;
  hooks.worktree_removal(git::remove_worktree_hook)?;
  expected_outputs_turn::register(hooks)?;
  memo_size::register(hooks)?;
  review_verdict::register(hooks)?;
  session_archive::register(hooks)?;
  hooks.service(Arc::new(SessionArchiveScanner::new(runtime.clone())))?;
  hooks.service(Arc::new(IdleCompactionStartupService::new(runtime.clone())))?;
  let let_go_runtime = runtime.clone();
  hooks.let_go_step(
    "task_execution",
    Arc::new(move |_features| recovery::let_go_step(Arc::clone(&let_go_runtime.get().adapter))),
  )
}
