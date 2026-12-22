//! The registration and the reader of the sessions that enabled scheduled tasks bind.

use super::contracts::HookError;
use super::runtime_hooks::{BoundTasksFn, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of the reader of each enabled scheduled task's bound session.
  pub fn bound_tasks(&mut self, read: BoundTasksFn) -> Result<(), HookError> {
    self.bound_tasks.insert_single("bound_tasks", read)
  }

  /// The registered reader, or `None` when no package registers one: such a server has no scheduled tasks.
  pub fn bound_tasks_reader(&self) -> Option<BoundTasksFn> {
    self.bound_tasks.values().next().copied()
  }
}
