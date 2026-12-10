//! The memory package's registration: the store's diff root and its turn contribution.

use std::path::Path;
use std::sync::Arc;

use charliebot_registry::{Registry, RegistryError};

use crate::memory::ensure_store;
use crate::store_root;
use crate::turn_contribution::MemoryTurn;

/// `register`: the store's diff root, then its turn contribution.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.diff_root("memory", store_root::memory_dir)?;
  registry.turn_contribution("memory", Arc::new(MemoryTurn))
}

/// The boot seeding of the store under the profile `home`: the scaffold and its commit gate, written before the server
/// serves a commit, so the gate names the running release's `charliebot`.
pub fn seed_at_boot(home: &Path) -> anyhow::Result<()> {
  ensure_store(&store_root::memory_dir_in(home))
}
