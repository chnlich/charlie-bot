//! The two read-only callbacks that let one feature reach another without a crate dependency. `features/taste`
//! registers [`TasteHooks`] and `features/artifacts` registers [`PageForksReader`], each once at startup. A caller in
//! another feature reads them through [`Registry::taste_hooks`] and [`Registry::page_forks`]. A registry that holds
//! no registration fails at that read.
//!
//! The signatures name only paths, strings, the store and the registry, so this layer depends on no feature type.

use std::path::Path;
use std::sync::Arc;

use charliebot_store::Store;

use crate::registry::{Registry, RegistryError};

/// The taste package's checks of a page's choice precedents, and the gate that a delivery passes through.
pub trait TasteHooks: Send + Sync {
  /// The `taste-cited` verdict of an HTML page: whether every choice precedent it cites is active, and its detail.
  fn check_citations(&self, html: &str, home: &Path) -> anyhow::Result<(bool, String)>;

  /// Starts the taste-match check of `page` in the calling session, or reuses a live or completed one that already
  /// covers the page's open forks. Returns the line that reports which.
  fn spawn_taste_check(
    &self,
    registry: &Registry,
    repo_root: &Path,
    home: &Path,
    session_id: &str,
    page: &Path,
  ) -> anyhow::Result<String>;

  /// The reason a page of the calling session may not be delivered yet, or `None` when it may go out.
  /// `store` is the live store of a server caller; a caller without one reads the session's files.
  fn check_delivery_page(
    &self,
    registry: &Registry,
    store: Option<&Store>,
    home: &Path,
    session_id: &str,
    page: &Path,
  ) -> anyhow::Result<Option<String>>;

  /// The reason a reply text may not be delivered yet: every local file its links name runs the page gate.
  fn check_delivery_text(
    &self,
    registry: &Registry,
    store: Option<&Store>,
    home: &Path,
    session_id: &str,
    text: &str,
  ) -> anyhow::Result<Option<String>>;
}

/// The artifacts package's reader of a page's open forks.
pub trait PageForksReader: Send + Sync {
  /// The normalized question of each open fork of `page`, in page order.
  fn open_fork_questions(&self, page: &Path) -> anyhow::Result<Vec<String>>;
}

impl Registry {
  /// The registration of the taste hooks, which `features/taste` makes once at startup.
  pub fn register_taste_hooks(&mut self, hooks: Arc<dyn TasteHooks>) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.taste_hooks.insert_single(package, "taste_hooks", hooks)
  }

  /// The registered taste hooks; a registry with none fails rather than gating a page without them.
  pub fn taste_hooks(&self) -> anyhow::Result<Arc<dyn TasteHooks>> {
    self.taste_hooks.values().next().cloned().ok_or_else(|| anyhow::anyhow!("no package registers the taste hooks"))
  }

  /// The registration of the page-forks reader, which `features/artifacts` makes once at startup.
  pub fn register_page_forks(&mut self, reader: Arc<dyn PageForksReader>) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.page_forks.insert_single(package, "page_forks", reader)
  }

  /// The registered page-forks reader; a registry with none fails rather than reading a page's forks without it.
  pub fn page_forks(&self) -> anyhow::Result<Arc<dyn PageForksReader>> {
    self
      .page_forks
      .values()
      .next()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("no package registers the page forks reader"))
  }
}
