//! The registry's held-run slot: the startup registration of the held-run reader and its read. The trait lives in
//! `held_run_hooks`, which names no registry type, so the accessors on [`RuntimeHooks`] live here, where both names are
//! in scope.

use std::sync::Arc;

use crate::held_run_hooks::HeldRunsReader;
use crate::hooks::{HookError, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of the held-run reader, which `runtime/tasks` makes once at startup.
  pub fn register_held_runs(&mut self, reader: Arc<dyn HeldRunsReader>) -> Result<(), HookError> {
    self.held_runs.insert_single("held_runs", reader)
  }

  /// The registered held-run reader; a registry with none fails rather than showing held runs without their reasons.
  pub fn held_runs(&self) -> anyhow::Result<Arc<dyn HeldRunsReader>> {
    self
      .held_runs
      .values()
      .next()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("no package registers the held run reader"))
  }
}
