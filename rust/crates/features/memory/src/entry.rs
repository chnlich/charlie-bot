//! The memory package's registration: the store's diff root and its turn contribution, and the entries reader that the
//! on-demand context engine reads through the registry.

use std::path::Path;
use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::memory_hooks::{MemoryEntriesReader, MemoryEntryView};
use charliebot_services::{HookError, RuntimeHooks};

use crate::memory::{ensure_store, load_store, resident_topic_names};
use crate::store_root;
use crate::turn_contribution::MemoryTurn;

/// `register`: the store's diff root, then its turn contribution.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.diff_root("memory", store_root::memory_dir)?;
  registry.turn_contribution("memory", Arc::new(MemoryTurn))
}

/// The memory store's entries reader, which `app/wiring` registers for the on-demand context engine.
pub struct MemoryEntries;

impl MemoryEntriesReader for MemoryEntries {
  fn list_entries(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<MemoryEntryView>> {
    let store = load_store(&store_root::memory_dir(cfg))?;
    let resident = resident_topic_names(&store);
    let views = store
      .entries
      .iter()
      .map(|entry| {
        let topic = entry.topic.clone().expect("a validated entry names its topic");
        MemoryEntryView {
          id: entry.id(),
          is_resident: resident.contains(topic.as_str()),
          topic,
          slug: entry.slug.clone(),
          scope: entry.scope.clone(),
          audience: entry.audience.clone().unwrap_or_default(),
          title: entry.title.clone(),
          body: entry.body.clone(),
          path: entry.path.clone(),
        }
      })
      .collect();
    Ok(views)
  }
}

/// The boot seeding of the store under the profile `home`: the scaffold and its commit gate, written before the server
/// serves a commit, so the gate names the running release's `charliebot`.
pub fn seed_at_boot(home: &Path) -> anyhow::Result<()> {
  ensure_store(&store_root::memory_dir_in(home))
}
