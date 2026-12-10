//! The registry's two taste callback slots: the startup registration of the taste hooks and the page-forks reader, and
//! their reads. The traits live in `taste_hooks`, which names no registry type, so the accessors on [`Registry`] live
//! here, where both names are in scope.

use std::sync::Arc;

use crate::registry::{FeatureContext, Registry, RegistryError};
use crate::taste_hooks::{PageForksReader, PageForksSource, ShorthandText, TasteHooks};

impl FeatureContext {
  /// The `shorthand-glossed` refusal for the texts a command would deliver, under this profile's home, or `None` when
  /// each text passes. Each command that delivers text calls it before it records or sends anything.
  pub fn refuse_unglossed(&self, texts: &[ShorthandText<'_>]) -> anyhow::Result<Option<String>> {
    let config = self.config.get()?;
    self.registry.taste_hooks()?.check_shorthand_texts(texts, &config.charliebot_home)
  }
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

impl PageForksSource for Registry {
  fn page_forks_reader(&self) -> anyhow::Result<Arc<dyn PageForksReader>> {
    self.page_forks()
  }
}
