//! The memory entries reader of the recovery stack: the stack holds no memory entries, so the on-demand context delivers
//! no master memory.

use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::memory_hooks::{MemoryEntriesReader, MemoryEntryView};
use charliebot_services::{HookError, RuntimeHooks};

struct EmptyMemoryEntries;

impl MemoryEntriesReader for EmptyMemoryEntries {
  fn list_entries(&self, _cfg: &CharlieBotConfig) -> anyhow::Result<Vec<MemoryEntryView>> {
    Ok(Vec::new())
  }
}

/// Registers the reader that lists no memory entries.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_memory_entries(Arc::new(EmptyMemoryEntries))
}
