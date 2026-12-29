//! The read-only memory-entry reader that lets the on-demand context engine see the memory store without a crate
//! dependency on `features/memory`. `features/memory` implements [`MemoryEntriesReader`], and `app/wiring` registers it
//! once at startup. A caller reads it through the `RuntimeHooks` accessors in `memory_slots`. A registry without a
//! registration fails at that read.
//!
//! The reader returns owned views and writes nothing, so the module names no feature type and no registry type.

use std::path::PathBuf;

use charliebot_core::config::CharlieBotConfig;

const MEMORY_REF_PREFIX: &str = "memory:";

/// The ref of the memory entry `id` (`<topic>/<slug>`), as `memory:<id>`. A delivered prompt source and an on-demand
/// catalog item both name the entry by it.
pub fn memory_ref(id: &str) -> String {
  format!("{MEMORY_REF_PREFIX}{id}")
}

/// The entry id in a memory ref, or `None` for any other ref.
pub fn memory_ref_id(reference: &str) -> Option<&str> {
  reference.strip_prefix(MEMORY_REF_PREFIX)
}

/// One memory entry as the on-demand context engine sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryEntryView {
  /// `<topic>/<slug>`, the entry's identity.
  pub id: String,
  /// The topic that holds the entry.
  pub topic: String,
  /// The entry's file name without its extension.
  pub slug: String,
  /// The scope the entry declares, when it declares one.
  pub scope: Option<String>,
  /// The audiences the entry declares; empty when it declares none.
  pub audience: Vec<String>,
  /// The entry's title line.
  pub title: String,
  /// The entry's body text, without its header.
  pub body: String,
  /// The entry's file path.
  pub path: PathBuf,
  /// Whether the entry's topic is resident, so that its body loads with the manager's start prompt.
  pub is_resident: bool,
}

/// The memory store's entries, read from the profile's memory directory.
pub trait MemoryEntriesReader: Send + Sync {
  /// Every valid entry of the store under `cfg`'s profile home. A store that fails validation fails the read.
  fn list_entries(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<MemoryEntryView>>;
}
