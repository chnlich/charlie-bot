//! The tasks package's registration: the task routes, the delegation and ssh GPU guard config, the execution and
//! recovery steps and the worktree removal hook.

use charliebot_registry::{Registry, RegistryError};

use crate::{archive_scanner, delegate_origin, execution, git, recovery, routes, session_archive, ssh_gpu_guard};

/// Register task orchestration routes, the delegation config and the execution startup step.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.router_patterns(routes::routes, routes::ROUTE_PATTERNS)?;
  registry.config_section(delegate_origin::section())?;
  registry.config_section(ssh_gpu_guard::section())?;
  registry.pre_recovery_step("task_execution", execution::pre_recovery_step)?;
  registry.recovery_step("task_recovery", recovery::recovery_step)?;
  registry.worktree_removal(git::remove_worktree_hook)?;
  session_archive::register(registry)?;
  archive_scanner::register(registry)?;
  registry.let_go_step("task_execution", recovery::let_go_step)
}
