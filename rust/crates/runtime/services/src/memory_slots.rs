//! The registry's memory-entry slot: the startup registration of the entries reader and its read. The trait lives in
//! `memory_hooks`, which names no registry type, so the accessors on [`RuntimeHooks`] live here, where both names are
//! in scope.

use std::sync::Arc;

use crate::hooks::{HookError, RuntimeHooks};
use crate::memory_hooks::MemoryEntriesReader;

impl RuntimeHooks {
  /// The registration of the memory-entry reader, which `app/wiring` makes once at startup.
  pub fn register_memory_entries(
    &mut self,
    reader: Arc<dyn MemoryEntriesReader>,
  ) -> Result<(), HookError> {
    self.memory_entries.insert_single("memory_entries", reader)
  }

  /// The registered memory-entry reader; a registry with none fails rather than building the on-demand context without
  /// the memory entries.
  pub fn memory_entries(&self) -> anyhow::Result<Arc<dyn MemoryEntriesReader>> {
    self
      .memory_entries
      .values()
      .next()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("no package registers the memory entries reader"))
  }
}
